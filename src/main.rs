use std::{
    collections::HashSet,
    env,
    error::Error,
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::{Command, Stdio},
};

use clap::{Parser, Subcommand};
use entity::{file_tag, tag, tagged_file};
use sea_orm::{
    ActiveValue, ColumnTrait, Database, DbConn, DbErr, EntityTrait, ModelTrait, QueryFilter,
};

pub mod entity;

// A CLI tool to tag files and search for files by tags.
#[derive(Debug, Parser)]
#[command(name = "tagfer")]
#[command(about = "A CLI tool to tag files and search for files by tags.")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Tags a file
    #[command(arg_required_else_help = true)]
    Tag {
        /// The file to tag
        file: String,
        /// Tags to add
        tags: Vec<String>,
    },
    /// Searches for files with tag/s
    #[command(arg_required_else_help = true)]
    Search {
        /// Tags to search for
        tags: Vec<String>,
    },
    /// Lists all tracked files with their tags
    List,
}

#[derive(Debug, Clone)]
struct File {
    /// The inode of the file
    inode: i64,
    /// The device the file is on
    device: String,
    /// The location of the file
    path: String,
}

async fn setup_database() -> Result<DbConn, Box<dyn Error>> {
    let home = env::var("HOME").expect("HOME environment variable not set");
    let path = PathBuf::from(home)
        .join(".cache")
        .join("tagfer")
        .join("tagfer.db");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let sqlite_path = format!("sqlite://{}?mode=rwc", path.to_string_lossy());
    let db = Database::connect(sqlite_path).await?;
    db.get_schema_registry("tagfer::entity::*")
        .sync(&db)
        .await?;
    Ok(db)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db = setup_database().await?;
    let args = Cli::parse();
    match args.command {
        Commands::Tag { file, tags } => {
            tag_file(&db, file, tags).await?;
        }
        Commands::Search { tags } => {
            search_files(&db, &tags)
                .await?
                .iter()
                .for_each(|f| println!("{f}"));
        }
        Commands::List => {
            list_files(&db).await?;
        }
    }
    db.close().await?;
    Ok(())
}

async fn search_files(db: &DbConn, tags: &[String]) -> Result<Vec<String>, Box<dyn Error>> {
    if tags.is_empty() {
        println!("No tags provided.");
        return Ok(vec![]);
    }
    let mut target_file_ids: Option<HashSet<i32>> = None;
    for tag in tags {
        let fts = file_tag::Entity::find()
            .filter(file_tag::Column::TagName.eq(tag))
            .all(db)
            .await?;
        let current_ids: HashSet<i32> = fts.into_iter().map(|ft| ft.file_id).collect();
        if let Some(existing) = &mut target_file_ids {
            existing.retain(|id| current_ids.contains(id));
        } else {
            target_file_ids = Some(current_ids);
        }
    }
    let file_ids_to_search = target_file_ids.unwrap_or_default();
    if file_ids_to_search.is_empty() {
        println!("No files found matching the given tags.");
        return Ok(vec![]);
    }
    let mut found_files: Vec<String> = Vec::new();
    let files = tagged_file::Entity::find()
        .filter(tagged_file::Column::Id.is_in(file_ids_to_search))
        .all(db)
        .await?;
    for file in files {
        let inode = file.inode;
        let device = file.device.clone();
        if let Ok(meta) = fs::metadata(&file.last_known_path)
            && meta.ino() as i64 == inode
            && meta.dev().to_string() == device
        {
            found_files.push(file.last_known_path.clone());
            continue;
        }
        let file_data = File {
            inode,
            device,
            path: String::new(),
        };
        let found_file = find_file_fs(&file_data).await;
        if let Some(f) = found_file {
            let mut am: tagged_file::ActiveModel = file.into();
            am.last_known_path = ActiveValue::Set(f.clone());
            tagged_file::Entity::update(am).exec(db).await?;
            found_files.push(f);
        } else {
            handle_missing_file(db, file).await?;
        }
    }
    Ok(found_files)
}

/// Interactively handle a file whose path is stale and which could not be located
/// by scanning the filesystem. Prompts the user to remove the entry or supply a
/// new path. If the user just presses Enter (empty input) the entry is left alone.
async fn handle_missing_file(db: &DbConn, file: tagged_file::Model) -> Result<(), Box<dyn Error>> {
    eprintln!(
        "File not found: {} (inode {})",
        file.last_known_path, file.inode
    );
    eprint!("Remove this entry? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim().eq_ignore_ascii_case("y") {
        tagged_file::Entity::delete_by_id(file.id).exec(db).await?;
        eprintln!("Entry removed.");
        return Ok(());
    }
    eprint!("Enter new path (or press Enter to skip): ");
    io::stderr().flush()?;
    let mut new_path_input = String::new();
    io::stdin().read_line(&mut new_path_input)?;
    let trimmed = new_path_input.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let abs_path = fs::canonicalize(trimmed)?;
    let meta = fs::metadata(&abs_path)?;
    let new_inode = meta.ino() as i64;
    let new_device = meta.dev().to_string();
    if new_inode != file.inode || new_device != file.device {
        eprintln!(
            "Selected path does not match tracked file identity.\n  tracked: inode={}, device={}\n  selected: inode={}, device={}",
            file.inode, file.device, new_inode, new_device
        );
        eprint!("Override inode/device with selected file? [y/N] ");
        io::stderr().flush()?;
        let mut override_answer = String::new();
        io::stdin().read_line(&mut override_answer)?;
        if !override_answer.trim().eq_ignore_ascii_case("y") {
            eprintln!("Entry left unchanged.");
            return Ok(());
        }
    }
    let mut am: tagged_file::ActiveModel = file.into();
    am.last_known_path = ActiveValue::Set(abs_path.to_string_lossy().into_owned());
    am.inode = ActiveValue::Set(new_inode);
    am.device = ActiveValue::Set(new_device);
    tagged_file::Entity::update(am).exec(db).await?;
    eprintln!("Path updated to {abs_path:?}.");
    Ok(())
}

async fn list_files(db: &DbConn) -> Result<(), DbErr> {
    let files = tagged_file::Entity::find().all(db).await?;
    if files.is_empty() {
        println!("No tracked files.");
        return Ok(());
    }
    for file in files {
        let tags = file
            .find_related(tag::Entity)
            .all(db)
            .await?
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>();
        println!("{}", file.last_known_path);
        println!("  tags: {}", tags.join(", "));
    }
    Ok(())
}

async fn tag_file(db: &DbConn, file: String, tags: Vec<String>) -> Result<(), Box<dyn Error>> {
    let abs_path = fs::canonicalize(&file)?;
    let meta = fs::metadata(&abs_path)?;
    let inode = meta.ino() as i64;
    let device = meta.dev().to_string();
    let existing_file = find_file_db(db, inode, &device).await?;
    let file = File {
        inode,
        device,
        path: abs_path.to_string_lossy().into_owned(),
    };
    let file_id = get_file_id(db, &file, existing_file).await?;
    for tag in &tags {
        create_tag_if_not_exist(db, tag).await?;
        add_tag_to_file(db, file_id, tag).await?;
    }
    println!("Tagged {abs_path:?} with {tags:?}");
    Ok(())
}

async fn find_file_fs(file: &File) -> Option<String> {
    let mut child = Command::new("fd")
        .arg("-a")
        .arg("-t")
        .arg("f")
        .arg("-u")
        .arg("^")
        .arg("/")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| eprintln!("Error running fd command for inode {}", file.inode))
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = BufReader::new(stdout);
    for line in reader.lines().map_while(Result::ok) {
        if let Ok(meta) = fs::metadata(&line)
            && meta.ino() as i64 == file.inode
            && meta.dev().to_string() == file.device
        {
            let _ = child.kill();
            return Some(line);
        }
    }
    let _ = child.kill();
    None
}

async fn find_file_db(
    db: &sea_orm::DatabaseConnection,
    inode: i64,
    device: &String,
) -> Result<Option<tagged_file::Model>, Box<dyn Error + 'static>> {
    let existing_file = tagged_file::Entity::find()
        .filter(tagged_file::Column::Inode.eq(inode))
        .filter(tagged_file::Column::Device.eq(device))
        .one(db)
        .await?;
    Ok(existing_file)
}

async fn add_tag_to_file(db: &DbConn, file_id: i32, tag_name: &str) -> Result<(), DbErr> {
    let file_tag = file_tag::ActiveModel {
        file_id: ActiveValue::Set(file_id),
        tag_name: ActiveValue::Set(tag_name.to_owned()),
    };
    file_tag::Entity::insert(file_tag)
        .on_conflict_do_nothing_on([file_tag::Column::FileId, file_tag::Column::TagName])
        .exec(db)
        .await?;
    Ok(())
}

async fn create_tag_if_not_exist(db: &DbConn, tag_name: &str) -> Result<(), DbErr> {
    let tag = tag::ActiveModel {
        name: ActiveValue::Set(tag_name.to_owned()),
    };
    tag::Entity::insert(tag)
        .on_conflict_do_nothing_on([tag::Column::Name])
        .exec(db)
        .await?;
    Ok(())
}

async fn get_file_id(
    db: &DbConn,
    file: &File,
    existing_file: Option<tagged_file::Model>,
) -> Result<i32, DbErr> {
    let file_id = match existing_file {
        Some(f) => {
            if f.last_known_path != file.path {
                update_tagged_file_path(db, f.id, f.last_known_path).await?
            } else {
                f.id
            }
        }
        None => create_tagged_file(db, file).await?,
    };
    Ok(file_id)
}

async fn update_tagged_file_path(db: &DbConn, id: i32, path: String) -> Result<i32, DbErr> {
    let model = tagged_file::ActiveModel {
        id: ActiveValue::Set(id),
        inode: ActiveValue::NotSet,
        device: ActiveValue::NotSet,
        last_known_path: ActiveValue::Set(path.to_owned()),
    };
    Ok(tagged_file::Entity::update(model).exec(db).await?.id)
}

async fn create_tagged_file(db: &DbConn, f: &File) -> Result<i32, DbErr> {
    let model = tagged_file::ActiveModel {
        inode: ActiveValue::Set(f.inode),
        device: ActiveValue::Set(f.device.to_owned()),
        last_known_path: ActiveValue::Set(f.path.to_owned()),
        ..Default::default()
    };
    Ok(tagged_file::Entity::insert(model)
        .exec(db)
        .await?
        .last_insert_id)
}
