use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "tagged_files")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub inode: i64,
    pub device: String,
    pub last_known_path: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl Related<super::tag::Entity> for Entity {
    fn to() -> RelationDef {
        super::file_tag::Relation::Tag.def()
    }

    fn via() -> Option<RelationDef> {
        Some(super::file_tag::Relation::TaggedFile.def().rev())
    }
}

impl ActiveModelBehavior for ActiveModel {}
