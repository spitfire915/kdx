//! Checks against `captures/linux-server-settings.pcapng`: the rename in 172
//! and the next login's 105.

use kdx_proto::msg::server_info::{ServerInfo, ServerSettings};
use kdx_proto::session::MessageType;

mod common;

/// Frames 40 and 41: the 172 of the first login, port 45150, which the
/// server answers with 173; frame 80: the 105 of the second login, port
/// 40560. The 172's name length byte is the length of the name that 105
/// reports.
#[test]
fn renamed_172_length_byte_matches_the_next_105() {
    let first = common::session(
        include_bytes!("fixtures/linux-server-settings-45150.c2s.bin"),
        include_bytes!("fixtures/linux-server-settings-45150.s2c.bin"),
    );
    let (_, set) = first
        .iter()
        .find(|(h, _)| h.kind == MessageType::SET_SERVER_SETTINGS)
        .expect("a 172");
    assert!(first
        .iter()
        .any(|(h, _)| h.kind == MessageType::SET_SERVER_SETTINGS_DONE));
    let settings = ServerSettings::decode(set).unwrap();
    assert_eq!(settings.main.name, b"Lab Server");
    let second = common::session(
        include_bytes!("fixtures/linux-server-settings-40560.c2s.bin"),
        include_bytes!("fixtures/linux-server-settings-40560.s2c.bin"),
    );
    let (_, info) = second
        .iter()
        .find(|(h, _)| h.kind == MessageType::SERVER_INFO)
        .expect("a 105");
    let info = ServerInfo::decode(info).unwrap();
    assert_eq!(info.name, b"Lab Server");
    assert_eq!(
        usize::from(set[ServerSettings::HEADER_LEN + 0x52]),
        info.name.len()
    );
}
