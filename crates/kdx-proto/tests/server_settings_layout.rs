//! The layouts of a settings blob that the server accepts, built by hand: no
//! capture has an allow/deny record or sections out of order. The tracker
//! records of `captures/linux-tracker.pcapng` are in `linux_tracker_settings.rs`.

use kdx_proto::msg::chat::ChatRecord;
use kdx_proto::msg::server_info::{AddressRule, ServerGreeting, ServerSettings, TrackerEntry};
use kdx_proto::msg::EncodeError;

fn put_table(blob: &mut [u8], index: usize, offset: usize, len: usize) {
    let at = 0x0c + 8 * index;
    blob[at..at + 4].copy_from_slice(&(offset as u32).to_be_bytes());
    blob[at + 4..at + 8].copy_from_slice(&(len as u32).to_be_bytes());
}

fn tracker() -> TrackerEntry {
    TrackerEntry {
        name: b"Tracker".to_vec(),
        address: b"tracker.example".to_vec(),
        groups: b"Lab".to_vec(),
        ..TrackerEntry::default()
    }
}

/// The server reads each section at its table offset, in any order.
#[test]
fn decodes_sections_in_any_table_order() {
    let settings = ServerSettings {
        trackers: vec![tracker()],
        greeting: Some(ServerGreeting {
            text: b"Hello".to_vec(),
            ..ServerGreeting::default()
        }),
        ..ServerSettings::default()
    };
    let canonical = settings.encode().unwrap();
    let main = settings.section(ServerSettings::MAIN);
    let greeting = settings.section(ServerSettings::GREETING);
    let trackers = settings.section(ServerSettings::TRACKERS);
    let mut blob = canonical[..ServerSettings::HEADER_LEN].to_vec();
    for (index, bytes) in [
        (ServerSettings::MAIN, &main),
        (ServerSettings::GREETING, &greeting),
        (ServerSettings::TRACKERS, &trackers),
    ] {
        blob.resize(blob.len().next_multiple_of(4), 0);
        let at = blob.len();
        put_table(&mut blob, index, at, bytes.len());
        blob.extend_from_slice(bytes);
    }
    blob.resize(blob.len().next_multiple_of(4), 0);
    assert_ne!(blob, canonical);
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.trackers, settings.trackers);
    assert_eq!(decoded.greeting, settings.greeting);
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// The server does not pad the icon, so a blob that ends with it can end unpadded.
#[test]
fn unpadded_trailing_icon_round_trips() {
    let settings = ServerSettings {
        icon: Some(vec![1, 2, 3, 4, 5]),
        ..ServerSettings::default()
    };
    let blob = settings.encode().unwrap();
    let icon = settings.sections()[ServerSettings::ICON];
    assert_eq!(blob.len(), icon.offset as usize + 5);
    assert_eq!(blob.len() % 4, 1);
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.icon.as_deref(), Some(&[1, 2, 3, 4, 5][..]));
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// Byte 0x54 of the main section and the allow/deny `u16` are kept as they are.
#[test]
fn ignored_54_and_allow_flag_take_any_value() {
    let settings = ServerSettings {
        allow_deny: vec![AddressRule {
            allow_raw: 7,
            address: b"10.0.0.*".to_vec(),
            ..AddressRule::default()
        }],
        ..ServerSettings::default()
    };
    let mut blob = settings.encode().unwrap();
    blob[ServerSettings::HEADER_LEN + 0x54] = 0x7f;
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.main.ignored_54, 0x7f);
    assert_eq!(decoded.allow_deny[0].allow_raw, 7);
    assert!(!decoded.allow_deny[0].allow());
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// A length byte holds at most 255; a longer string is an error, not cut.
#[test]
fn overlong_strings_fail_to_encode() {
    let long = vec![b'x'; 256];
    let mut settings = ServerSettings::default();
    settings.main.name = long.clone();
    assert!(matches!(settings.encode(), Err(EncodeError::TooLong(_))));
    let settings = ServerSettings {
        trackers: vec![TrackerEntry {
            name: long.clone(),
            ..TrackerEntry::default()
        }],
        ..ServerSettings::default()
    };
    assert!(matches!(settings.encode(), Err(EncodeError::TooLong(_))));
    let settings = ServerSettings {
        chats: vec![ChatRecord {
            name: long,
            ..ChatRecord::default()
        }],
        ..ServerSettings::default()
    };
    assert!(matches!(settings.encode(), Err(EncodeError::TooLong(_))));
}

/// A tracker record has twelve length bytes at 0x14 to 0x1f, and its strings
/// follow in that order.
#[test]
fn tracker_entry_strings_follow_the_twelve_lengths() {
    let mut record = vec![0; TrackerEntry::HEADER_LEN];
    record[0] = 0xaa;
    for i in 0..12u8 {
        record[0x14 + usize::from(i)] = i + 1;
    }
    for i in 0..12u8 {
        record.extend(std::iter::repeat_n(b'a' + i, usize::from(i) + 1));
    }
    record.resize(record.len().next_multiple_of(4), 0);
    let (entry, len) = TrackerEntry::decode(&record).unwrap();
    assert_eq!(len, record.len());
    assert_eq!(entry.name, b"a");
    assert_eq!(entry.comments, b"bb");
    assert_eq!(entry.address, b"ccc");
    assert_eq!(entry.login, b"dddd");
    assert_eq!(entry.str_18, b"eeeee");
    assert_eq!(entry.str_19, b"ffffff");
    assert_eq!(entry.groups, b"ggggggg");
    assert_eq!(entry.str_1f, b"llllllllllll");
    assert_eq!(entry.encode().unwrap(), record);
}

fn table_len(blob: &[u8], index: usize) -> usize {
    let at = 0x0c + 8 * index + 4;
    u32::from_be_bytes(blob[at..at + 4].try_into().unwrap()) as usize
}

/// The server reads a section's length from the table, so the last record
/// of a section may end without its padding.
#[test]
fn main_section_ending_unpadded_round_trips() {
    let mut settings = ServerSettings::default();
    settings.main.description = b"x".to_vec();
    let mut blob = settings.encode().unwrap();
    assert_eq!(table_len(&blob, ServerSettings::MAIN), 0x68);
    put_table(&mut blob, ServerSettings::MAIN, 0x70, 0x67);
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.main.description, b"x");
    assert_eq!(decoded.main.padding, Some(Vec::new()));
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// As [`main_section_ending_unpadded_round_trips`], for the last tracker.
#[test]
fn tracker_section_ending_unpadded_round_trips() {
    let settings = ServerSettings {
        trackers: vec![tracker(), tracker()],
        ..ServerSettings::default()
    };
    let mut blob = settings.encode().unwrap();
    let section = settings.sections()[ServerSettings::TRACKERS];
    assert_eq!(section.len, 2 * 60);
    put_table(
        &mut blob,
        ServerSettings::TRACKERS,
        section.offset as usize,
        2 * 60 - 3,
    );
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.trackers.len(), 2);
    assert_eq!(decoded.trackers[0].padding, None);
    assert_eq!(decoded.trackers[1].padding, Some(Vec::new()));
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// Byte 0x6f is the tracker count; the records are read from the section
/// whatever it says, and the byte is written back as it was.
#[test]
fn tracker_count_byte_may_disagree_with_the_records() {
    let mut blob = ServerSettings::default().encode().unwrap();
    blob[0x6f] = 1;
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert!(decoded.trackers.is_empty());
    assert_eq!(decoded.layout.tracker_count_raw, Some(1));
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// Bytes between two sections are kept, whatever they are.
#[test]
fn nonzero_gap_between_sections_round_trips() {
    let settings = ServerSettings {
        trackers: vec![tracker()],
        ..ServerSettings::default()
    };
    let canonical = settings.encode().unwrap();
    let main = settings.section(ServerSettings::MAIN);
    let trackers = settings.section(ServerSettings::TRACKERS);
    let mut blob = canonical[..ServerSettings::HEADER_LEN].to_vec();
    blob.extend_from_slice(&main);
    blob.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x01]);
    let at = blob.len();
    put_table(&mut blob, ServerSettings::TRACKERS, at, trackers.len());
    blob.extend_from_slice(&trackers);
    blob.resize(blob.len().next_multiple_of(4), 0);
    let decoded = ServerSettings::decode(&blob).unwrap();
    assert_eq!(decoded.trackers, settings.trackers);
    assert_eq!(
        decoded.layout.gaps[ServerSettings::TRACKERS].as_deref(),
        Some(&[0xde, 0xad, 0xbe, 0xef, 0x01][..])
    );
    assert_eq!(decoded.encode().unwrap(), blob);
}

/// The bytes that pad the last section are kept when they are not zeros or
/// fall short.
#[test]
fn trailing_pad_round_trips() {
    let mut blob = ServerSettings::default().encode().unwrap();
    assert_eq!(table_len(&blob, ServerSettings::MAIN), 0x68);
    // "New Server" ends the main section at 0x66.
    put_table(&mut blob, ServerSettings::MAIN, 0x70, 0x66);
    for pad in [&[0x55, 0x66][..], &[0x55], &[0]] {
        blob.truncate(0x70 + 0x66);
        blob.extend_from_slice(pad);
        let decoded = ServerSettings::decode(&blob).unwrap();
        assert_eq!(decoded.layout.trailing_pad.as_deref(), Some(pad));
        assert!(decoded.trailing.is_empty());
        assert_eq!(decoded.encode().unwrap(), blob);
    }
}
