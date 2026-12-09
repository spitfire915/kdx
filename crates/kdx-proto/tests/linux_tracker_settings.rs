//! The server settings in `captures/linux-tracker.pcapng`: Client 1.620 beta 5 for Linux as
//! `admin` adds a tracker to Server 1.620, then edits its groups.

use kdx_proto::msg::server_info::{MainSettings, ServerSettings, SettingsSection, TrackerEntry};
use kdx_proto::session::{Header, MessageType};

mod common;

/// The admin who adds the tracker, port 42252: frames 4 to 21.
fn add() -> Vec<(Header, Vec<u8>)> {
    common::session(
        include_bytes!("fixtures/linux-tracker-42252.c2s.bin"),
        include_bytes!("fixtures/linux-tracker-42252.s2c.bin"),
    )
}

/// The admin who edits the groups, port 57100: frames 209 and 252.
fn edit() -> Vec<(Header, Vec<u8>)> {
    common::session(
        include_bytes!("fixtures/linux-tracker-57100.c2s.bin"),
        include_bytes!("fixtures/linux-tracker-57100.s2c.bin"),
    )
}

fn one(messages: &[(Header, Vec<u8>)], kind: MessageType) -> ServerSettings {
    let found: Vec<_> = messages.iter().filter(|(h, _)| h.kind == kind).collect();
    assert_eq!(found.len(), 1, "{kind}");
    let wire = &found[0].1;
    let settings = ServerSettings::decode(wire).unwrap();
    assert_eq!(&settings.encode().unwrap(), wire);
    settings
}

fn tracker(settings: &ServerSettings, groups: &[u8]) {
    let [entry]: &[TrackerEntry; 1] = settings.trackers.as_slice().try_into().unwrap();
    assert_eq!(entry.name, b"lab");
    assert_eq!(entry.comments, b"comments");
    assert_eq!(entry.address, b"127.0.0.1");
    assert_eq!(entry.login, b"trk-login");
    assert_eq!(entry.groups, groups);
    for empty in [
        &entry.str_18,
        &entry.str_19,
        &entry.str_1b,
        &entry.str_1c,
        &entry.str_1d,
        &entry.str_1e,
        &entry.str_1f,
    ] {
        assert!(empty.is_empty());
    }
}

#[test]
fn tracker_records() {
    let add = add();
    let edit = edit();
    let before = one(&add, MessageType::SERVER_SETTINGS_INFO); // frame 18
    let added = one(&add, MessageType::SET_SERVER_SETTINGS); // frame 20
    let stored = one(&edit, MessageType::SERVER_SETTINGS_INFO); // frame 209
    let edited = one(&edit, MessageType::SET_SERVER_SETTINGS); // frame 252

    assert!(before.trackers.is_empty());
    assert_eq!(before.layout.tracker_count_raw, None);
    tracker(&added, b"Lab, Lab2");
    tracker(&stored, b"Lab, Lab2");
    tracker(&edited, b"Lab");

    // 0x6f counts the records: 0 at frame 18, 1 at frames 20, 209 and 252.
    for (settings, count) in [(&before, 0), (&added, 1), (&stored, 1), (&edited, 1)] {
        let wire = settings.encode().unwrap();
        assert_eq!(wire[0x6f], count);
        assert_eq!(settings.main.port, 10700);
        assert_eq!(settings.main.history_max_file_size, 0x0010_0000);
    }

    // Bit 0 of flags is set with the tracker.
    assert_eq!(before.main.flags, MainSettings::GREETING_ENABLED);
    assert_eq!(
        added.main.flags,
        MainSettings::GREETING_ENABLED | MainSettings::REGISTER
    );

    // Section 1 holds the record, and the sections after it move down.
    let entry = |s: &ServerSettings, i| s.sections()[i];
    for (settings, len, greeting) in [
        (&added, 0x48, 0x120),
        (&stored, 0x48, 0x120),
        (&edited, 0x40, 0x118),
    ] {
        assert_eq!(entry(settings, 1), SettingsSection { offset: 0xd8, len });
        assert_eq!(entry(settings, 3).offset, greeting);
    }
}
