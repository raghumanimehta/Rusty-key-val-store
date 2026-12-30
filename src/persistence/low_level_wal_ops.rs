use thiserror::Error;
use crate::persistence::wal::Entry;
use std::fs::{File};
use std::io::{Write};

#[derive(Error, Debug)]
pub enum SerializationError {
    #[error("WAL payload exceeds 65,535 bytes")]
    PayloadTooLong,
}

#[derive(Error, Debug)]
pub enum WalWriteError {
    #[error("failed to serialize WAL entry: {0}")]
    Serialization(#[from] SerializationError),

    #[error("WAL I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Error, Debug)]
pub enum DeserializationError {
    #[error("WAL frame exceeds maximum size of {MAX_FRAME_SIZE} bytes")]
    FrameTooLong,

    #[error("WAL frame is truncated or shorter than its declared length")]
    FrameTooShort,

    #[error("WAL frame contains trailing bytes after checksum")]
    TrailingBytes,

    #[error("WAL checksum mismatch: expected {expected:#010x}, computed {actual:#010x}")]
    ChecksumMismatch { expected: u32, actual: u32 },

    #[error("WAL payload is shorter than the 3-byte header")]
    PayloadTooShort,

    #[error("unknown WAL operation byte: {0:#04x}")]
    InvalidOperation(u8),

    #[error("declared key length exceeds payload bounds")]
    KeyLengthOutOfBounds,

    #[error("DELETE operation must not contain value bytes")]
    UnexpectedValueForDelete,

    #[error("WAL key or value is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
}

const OP_INSERT: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_UPDATE: u8 = 3;

const WAL_ENTRY_MAX_BYTES: usize = u16::MAX as usize;
const PAYLOAD_LEN_BYTES: usize = 2;
const PAYLOAD_HEADER_BYTES: usize = 3; // 1 byte op + 2 bytes key length
const CHECKSUM_BYTES: usize = 4;
const FRAME_OVERHEAD: usize = PAYLOAD_LEN_BYTES + CHECKSUM_BYTES;
const MAX_FRAME_SIZE: usize = WAL_ENTRY_MAX_BYTES + FRAME_OVERHEAD;

// The payload length must fit in the frame's u16 length field.
fn serialize_payload(entry: Entry<'_>) -> Result<Vec<u8>, SerializationError> {
    let (op, key, val) = match entry {
        Entry::Insert { key, val } => (OP_INSERT, key.as_bytes(), val.as_bytes()),
        Entry::Delete { key } => (OP_DELETE, key.as_bytes(), &[][..]),
        Entry::Update { key, val } => (OP_UPDATE, key.as_bytes(), val.as_bytes()),
    };
    // 1 byte for OP; 2 bytes for storing length of key
    let payload_len = 3 + key.len() + val.len();
    if payload_len > WAL_ENTRY_MAX_BYTES {
        return Err(SerializationError::PayloadTooLong);
    }

    let mut serialized_payload = Vec::with_capacity(payload_len);
    serialized_payload.push(op);
    serialized_payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
    serialized_payload.extend_from_slice(key);
    serialized_payload.extend_from_slice(val);
    Ok(serialized_payload)
}

fn deserialize_frame(
    frame: &'_ [u8],
) -> Result<Entry<'_>, DeserializationError> {
    if frame.len() > MAX_FRAME_SIZE {
        return Err(DeserializationError::FrameTooLong);
    }

    let payload_len_bytes: [u8; PAYLOAD_LEN_BYTES] = frame
        .get(..PAYLOAD_LEN_BYTES)
        .ok_or(DeserializationError::FrameTooShort)?
        .try_into()
        .expect("slice length matches PAYLOAD_LEN_BYTES");

    let payload_len = u16::from_le_bytes(payload_len_bytes) as usize;
    let expected_frame_len = payload_len + FRAME_OVERHEAD;
    if frame.len() < expected_frame_len {
        return Err(DeserializationError::FrameTooShort);
    }
    if frame.len() > expected_frame_len {
        return Err(DeserializationError::TrailingBytes);
    }

    let payload_end = PAYLOAD_LEN_BYTES + payload_len;
    let (frame_without_checksum, checksum_slice) = frame.split_at(payload_end);
    let stored_checksum = u32::from_le_bytes(
        checksum_slice
            .try_into()
            .expect("checksum slice length matches CHECKSUM_BYTES"),
    );
    let computed_checksum = crc32fast::hash(frame_without_checksum);
    if computed_checksum != stored_checksum {
        return Err(DeserializationError::ChecksumMismatch {
            expected: stored_checksum,
            actual: computed_checksum,
        });
    }

    let payload = &frame_without_checksum[PAYLOAD_LEN_BYTES..];
    if payload.len() < PAYLOAD_HEADER_BYTES {
        return Err(DeserializationError::PayloadTooShort);
    }

    let op = payload[0];
    if !matches!(op, OP_INSERT | OP_DELETE | OP_UPDATE) {
        return Err(DeserializationError::InvalidOperation(op));
    }

    let key_len_bytes: [u8; 2] = payload[1..PAYLOAD_HEADER_BYTES]
        .try_into()
        .expect("key length slice is 2 bytes");
    let key_len = u16::from_le_bytes(key_len_bytes) as usize;

    let key_end = PAYLOAD_HEADER_BYTES + key_len;
    if key_end > payload.len() {
        return Err(DeserializationError::KeyLengthOutOfBounds);
    }

    let key_bytes = &payload[PAYLOAD_HEADER_BYTES..key_end];
    let val_bytes = &payload[key_end..];

    if op == OP_DELETE && !val_bytes.is_empty() {
        return Err(DeserializationError::UnexpectedValueForDelete);
    }

    let key = std::str::from_utf8(key_bytes)?;
    let entry = match op {
        OP_INSERT => Entry::Insert {
            key,
            val: std::str::from_utf8(val_bytes)?,
        },
        OP_DELETE => Entry::Delete { key },
        OP_UPDATE => Entry::Update {
            key,
            val: std::str::from_utf8(val_bytes)?,
        },
        _ => unreachable!("op validated above"),
    };

    Ok(entry)
}

fn prepare_serialized_frame(entry: Entry<'_>) -> Result<Vec<u8>, SerializationError> {
    let payload = serialize_payload(entry)?;
    let mut frame = Vec::with_capacity(payload.len() + FRAME_OVERHEAD);
    frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    frame.extend_from_slice(&payload);
    let checksum = crc32fast::hash(&frame);
    frame.extend_from_slice(&checksum.to_le_bytes());
    Ok(frame)
}

pub fn write_entry_low_level(entry: Entry<'_>, file: &mut File) -> Result<(), WalWriteError> {
    let frame = prepare_serialized_frame(entry)?;
    file.write_all(&frame)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- serialize_payload tests ---

    #[test]
    fn serialize_payload_small_insert() {
        let entry = Entry::Insert { key: "k", val: "v" };
        let payload = serialize_payload(entry).unwrap();

        assert_eq!(payload, [1, 1, 0, b'k', b'v']);
    }

    #[test]
    fn serialize_payload_max_length() {
        let key = "k".repeat(100);
        let value = "v".repeat(WAL_ENTRY_MAX_BYTES - 3 - key.len());
        let payload = serialize_payload(Entry::Insert { key: &key, val: &value }).unwrap();

        assert_eq!(payload.len(), WAL_ENTRY_MAX_BYTES);
        assert_eq!(payload[0], 1);
        assert_eq!(&payload[1..3], &(key.len() as u16).to_le_bytes());
        assert_eq!(&payload[3..3 + key.len()], key.as_bytes());
        assert_eq!(&payload[3 + key.len()..], value.as_bytes());
    }

    #[test]
    fn serialize_payload_rejects_oversized_payload() {
        let value = "v".repeat(WAL_ENTRY_MAX_BYTES - 3);
        // 1 byte over the u16::MAX payload limit
        assert!(matches!(
            serialize_payload(Entry::Insert { key: "k", val: &value }),
            Err(SerializationError::PayloadTooLong)
        ));

        // Key alone exceeding the limit
        let huge_key = "k".repeat(WAL_ENTRY_MAX_BYTES - 2);
        assert!(matches!(
            serialize_payload(Entry::Delete { key: &huge_key }),
            Err(SerializationError::PayloadTooLong)
        ));
    }

    #[test]
    fn serialize_payload_update_and_delete_ops() {
        let update_payload =
            serialize_payload(Entry::Update { key: "key", val: "val" }).unwrap();
        assert_eq!(update_payload, [3, 3, 0, b'k', b'e', b'y', b'v', b'a', b'l']);

        let delete_payload =
            serialize_payload(Entry::Delete { key: "key" }).unwrap();
        assert_eq!(delete_payload, [2, 3, 0, b'k', b'e', b'y']);
    }

    #[test]
    fn serialize_payload_empty_key_and_value() {
        let payload = serialize_payload(Entry::Insert { key: "", val: "" }).unwrap();
        assert_eq!(payload, [1, 0, 0]);
    }

    #[test]
    fn serialize_payload_utf8_and_little_endian_key_length() {
        // Multi-byte UTF-8: "🔑" is 4 bytes, "é" is 2 bytes
        let utf8_payload =
            serialize_payload(Entry::Insert { key: "🔑", val: "é" }).unwrap();
        assert_eq!(utf8_payload.len(), 3 + 4 + 2);
        assert_eq!(&utf8_payload[1..3], &[4, 0]);
        assert_eq!(&utf8_payload[3..7], "🔑".as_bytes());
        assert_eq!(&utf8_payload[7..], "é".as_bytes());

        // Key length > 255 to verify little-endian encoding (0x0102 -> [0x02, 0x01])
        let key = "a".repeat(0x0102);
        let le_payload =
            serialize_payload(Entry::Insert { key: &key, val: "" }).unwrap();
        assert_eq!(le_payload.len(), 3 + 0x0102);
        assert_eq!(&le_payload[1..3], &[0x02, 0x01]);
    }

    // --- prepare_frame tests ---

    #[test]
    fn frame_contains_length_payload_and_crc_in_wire_order() {
        let entry = Entry::Insert { key: "k", val: "v" };
        let frame = prepare_serialized_frame(entry).unwrap();

        assert_eq!(frame, [5, 0, 1, 1, 0, b'k', b'v', 0x69, 0xd8, 0xe7, 0x75]);
    }

    #[test]
    fn prepare_frame_max_length() {
        let key = "k".repeat(100);
        let value = "v".repeat(WAL_ENTRY_MAX_BYTES - 3 - key.len());
        let expected_payload =
            serialize_payload(Entry::Insert { key: &key, val: &value }).unwrap();
        let frame =
            prepare_serialized_frame(Entry::Insert { key: &key, val: &value }).unwrap();

        assert_eq!(frame.len(), MAX_FRAME_SIZE);
        assert_eq!(&frame[..PAYLOAD_LEN_BYTES], &[0xff, 0xff]);
        assert_eq!(
            &frame[PAYLOAD_LEN_BYTES..PAYLOAD_LEN_BYTES + expected_payload.len()],
            expected_payload.as_slice()
        );

        let expected_crc = crc32fast::hash(&frame[..frame.len() - CHECKSUM_BYTES]).to_le_bytes();
        assert_eq!(&frame[frame.len() - CHECKSUM_BYTES..], &expected_crc);
    }

    #[test]
    fn prepare_frame_rejects_oversized_payload() {
        let value = "v".repeat(WAL_ENTRY_MAX_BYTES - 3);
        assert!(matches!(
            prepare_serialized_frame(Entry::Insert { key: "k", val: &value }),
            Err(SerializationError::PayloadTooLong)
        ));
    }

    #[test]
    fn prepare_frame_update_and_delete_ops() {
        for (entry, expected_payload) in [
            (
                Entry::Update { key: "k", val: "v" },
                vec![3, 1, 0, b'k', b'v'],
            ),
            (
                Entry::Delete { key: "k" },
                vec![2, 1, 0, b'k'],
            ),
        ] {
            let frame = prepare_serialized_frame(entry).unwrap();
            let payload_len = expected_payload.len();

            assert_eq!(frame.len(), payload_len + FRAME_OVERHEAD);
            assert_eq!(&frame[..PAYLOAD_LEN_BYTES], &(payload_len as u16).to_le_bytes());
            assert_eq!(
                &frame[PAYLOAD_LEN_BYTES..PAYLOAD_LEN_BYTES + payload_len],
                expected_payload.as_slice()
            );

            let expected_crc =
                crc32fast::hash(&frame[..PAYLOAD_LEN_BYTES + payload_len]).to_le_bytes();
            assert_eq!(&frame[PAYLOAD_LEN_BYTES + payload_len..], &expected_crc);
        }
    }

    #[test]
    fn prepare_frame_empty_key_and_value() {
        let frame = prepare_serialized_frame(Entry::Insert { key: "", val: "" }).unwrap();

        assert_eq!(frame.len(), 3 + FRAME_OVERHEAD);
        assert_eq!(&frame[..PAYLOAD_LEN_BYTES], &[3, 0]);
        assert_eq!(&frame[PAYLOAD_LEN_BYTES..5], &[1, 0, 0]);
        let expected_crc = crc32fast::hash(&frame[..5]).to_le_bytes();
        assert_eq!(&frame[5..], &expected_crc);
    }

    #[test]
    fn prepare_frame_little_endian_payload_length_and_utf8() {
        // Choose lengths so total payload_len = 3 + 4 + 251 = 258 (0x0102 -> [0x02, 0x01])
        let key = "🔑"; // 4 bytes
        let value = "v".repeat(251);
        let frame = prepare_serialized_frame(Entry::Insert { key, val: &value }).unwrap();

        assert_eq!(frame.len(), 0x0102 + FRAME_OVERHEAD);
        assert_eq!(&frame[..PAYLOAD_LEN_BYTES], &[0x02, 0x01]);
        assert_eq!(&frame[PAYLOAD_LEN_BYTES..5], &[1, 4, 0]);
        assert_eq!(&frame[5..9], key.as_bytes());
        assert_eq!(&frame[9..PAYLOAD_LEN_BYTES + 0x0102], value.as_bytes());

        let expected_crc = crc32fast::hash(&frame[..PAYLOAD_LEN_BYTES + 0x0102]).to_le_bytes();
        assert_eq!(&frame[PAYLOAD_LEN_BYTES + 0x0102..], &expected_crc);
    }

    // --- deserialize_frame tests ---

    fn frame_with_valid_checksum(payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + FRAME_OVERHEAD);
        frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        frame.extend_from_slice(payload);
        let checksum = crc32fast::hash(&frame);
        frame.extend_from_slice(&checksum.to_le_bytes());
        frame
    }

    #[test]
    fn deserialize_round_trip_insert_update_delete() {
        let insert_frame =
            prepare_serialized_frame(Entry::Insert { key: "k", val: "v" }).unwrap();
        assert_eq!(
            deserialize_frame(&insert_frame).unwrap(),
            Entry::Insert { key: "k", val: "v" }
        );

        let update_frame =
            prepare_serialized_frame(Entry::Update { key: "key", val: "new_val" }).unwrap();
        assert_eq!(
            deserialize_frame(&update_frame).unwrap(),
            Entry::Update { key: "key", val: "new_val" }
        );

        let delete_frame =
            prepare_serialized_frame(Entry::Delete { key: "key" }).unwrap();
        assert_eq!(
            deserialize_frame(&delete_frame).unwrap(),
            Entry::Delete { key: "key" }
        );
    }

    #[test]
    fn deserialize_empty_key_and_value() {
        let frame = prepare_serialized_frame(Entry::Insert { key: "", val: "" }).unwrap();
        assert_eq!(
            deserialize_frame(&frame).unwrap(),
            Entry::Insert { key: "", val: "" }
        );
    }

    #[test]
    fn deserialize_utf8_and_multibyte_lengths() {
        let key = "🔑".repeat(65); // 260 bytes (> 255)
        let value = "café_".repeat(60);
        let frame = prepare_serialized_frame(Entry::Update { key: &key, val: &value })
            .unwrap();
        assert_eq!(
            deserialize_frame(&frame).unwrap(),
            Entry::Update { key: &key, val: &value }
        );
    }

    #[test]
    fn deserialize_max_length_frame() {
        let key = "k".repeat(100);
        let value = "v".repeat(WAL_ENTRY_MAX_BYTES - PAYLOAD_HEADER_BYTES - key.len());
        let frame =
            prepare_serialized_frame(Entry::Insert { key: &key, val: &value }).unwrap();
        assert_eq!(
            deserialize_frame(&frame).unwrap(),
            Entry::Insert { key: &key, val: &value }
        );
    }

    #[test]
    fn deserialize_rejects_frame_too_long() {
        let oversized = vec![0u8; MAX_FRAME_SIZE + 1];
        assert!(matches!(
            deserialize_frame(&oversized),
            Err(DeserializationError::FrameTooLong)
        ));
    }

    #[test]
    fn deserialize_rejects_frame_too_short() {
        assert!(matches!(
            deserialize_frame(&[]),
            Err(DeserializationError::FrameTooShort)
        ));
        assert!(matches!(
            deserialize_frame(&[5]),
            Err(DeserializationError::FrameTooShort)
        ));

        let valid = prepare_serialized_frame(Entry::Insert { key: "k", val: "v" }).unwrap();
        // Truncated before checksum completes
        assert!(matches!(
            deserialize_frame(&valid[..valid.len() - 1]),
            Err(DeserializationError::FrameTooShort)
        ));
        // Truncated inside payload
        assert!(matches!(
            deserialize_frame(&valid[..4]),
            Err(DeserializationError::FrameTooShort)
        ));
    }

    #[test]
    fn deserialize_rejects_trailing_bytes() {
        let mut frame =
            prepare_serialized_frame(Entry::Insert { key: "k", val: "v" }).unwrap();
        frame.push(0x00);

        assert!(matches!(
            deserialize_frame(&frame),
            Err(DeserializationError::TrailingBytes)
        ));
    }

    #[test]
    fn deserialize_rejects_checksum_mismatch() {
        let valid = prepare_serialized_frame(Entry::Insert { key: "k", val: "v" }).unwrap();

        // Corrupt a payload byte
        let mut bad_payload = valid.clone();
        bad_payload[PAYLOAD_LEN_BYTES] ^= 0xff;
        assert!(matches!(
            deserialize_frame(&bad_payload),
            Err(DeserializationError::ChecksumMismatch { expected, actual }) if expected != actual
        ));

        // Corrupt a checksum byte
        let mut bad_crc = valid;
        *bad_crc.last_mut().unwrap() ^= 0x01;
        assert!(matches!(
            deserialize_frame(&bad_crc),
            Err(DeserializationError::ChecksumMismatch { expected, actual }) if expected != actual
        ));
    }

    #[test]
    fn deserialize_rejects_payload_too_short() {
        for short_payload in [&[][..], &[1], &[1, 0]] {
            let frame = frame_with_valid_checksum(short_payload);
            assert!(matches!(
                deserialize_frame(&frame),
                Err(DeserializationError::PayloadTooShort)
            ));
        }
    }

    #[test]
    fn deserialize_rejects_invalid_operation() {
        for bad_op in [0u8, 4u8, 255u8] {
            let frame = frame_with_valid_checksum(&[bad_op, 0, 0]);
            assert!(matches!(
                deserialize_frame(&frame),
                Err(DeserializationError::InvalidOperation(op)) if op == bad_op
            ));
        }
    }

    #[test]
    fn deserialize_rejects_key_length_out_of_bounds() {
        // Claims key_len = 5, but only 2 bytes follow the 3-byte header
        let frame = frame_with_valid_checksum(&[1, 5, 0, b'a', b'b']);
        assert!(matches!(
            deserialize_frame(&frame),
            Err(DeserializationError::KeyLengthOutOfBounds)
        ));
    }

    #[test]
    fn deserialize_rejects_unexpected_value_for_delete() {
        // DELETE (op = 2), key_len = 1 ("k"), plus extra value byte ("v")
        let frame = frame_with_valid_checksum(&[2, 1, 0, b'k', b'v']);
        assert!(matches!(
            deserialize_frame(&frame),
            Err(DeserializationError::UnexpectedValueForDelete)
        ));
    }

    #[test]
    fn deserialize_rejects_invalid_utf8() {
        // Invalid UTF-8 in key
        let bad_key_frame = frame_with_valid_checksum(&[1, 2, 0, 0xff, 0xfe, b'v']);
        assert!(matches!(
            deserialize_frame(&bad_key_frame),
            Err(DeserializationError::InvalidUtf8(_))
        ));

        // Invalid UTF-8 in value
        let bad_val_frame = frame_with_valid_checksum(&[1, 1, 0, b'k', 0xff, 0xfe]);
        assert!(matches!(
            deserialize_frame(&bad_val_frame),
            Err(DeserializationError::InvalidUtf8(_))
        ));
    }
}
