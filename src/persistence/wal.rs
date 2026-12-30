// Write ahead logs for preventing against crashes

/*
WAL format in a .txt file:

INSERT {key} {value}
UPDATE {key} {value}
DELETE {key} {value}

The WAL assumes that the operations have been validated by the caller. E.g. DELETE {key} {value} assumes
that the {key} exists in the database
 */
use std::fs::OpenOptions;
pub(crate) use crate::persistence::low_level_wal_ops::{write_entry_low_level, WalWriteError};

const WAL_PATH_STR: &str = "wal.bin";

#[derive(Debug, PartialEq, Eq)]
pub enum Entry<'a> {
    Insert { key: &'a str, val: &'a str },
    Update { key: &'a str, val: &'a str },
    Delete { key: &'a str },
}

// #[derive(Error, Debug)]

// enum FileOpError {
//     #[error("the file at {path} couldn't be opened")]
//      FileOpenError{ path: String },
// 
//     #[error("the file at {path} couldn't be written")]
//     FileWriteError { path: String }
// }
// 
pub fn write_entry_to_wal(entry: Entry<'_>) -> Result<(), WalWriteError> {
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(WAL_PATH_STR)?;

    write_entry_low_level(entry, &mut file)?;
    Ok(())
}
