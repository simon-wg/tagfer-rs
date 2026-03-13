# Tagfer

This is an application to add tags to files, and attempt to keep track of the files based on their inodes.

## Dependencies

- fd

## Purpose

I wanted to try using sea_orm to create a simple relational database.

## Usage

### Quick method

1. `cargo run -- --help`

### Building for release

1. `cargo build --release`

2. `./target/release/tagfer --help`
