//! Decodes KDX connections in a pcap or pcapng capture.
//!
//! Prints each UDP registration sent to the tracker port. Then, for each TCP connection
//! to the client, server, tracker, or GConsole port, prints both handshakes, finds the
//! account key from the candidate passwords, then decrypts and dumps every session message
//! in capture order.

mod audit;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use etherparse::{NetSlice, SlicedPacket, TransportSlice};
use kdx_proto::handshake::{compute_auth, Hello, Proof, SUB_PROTOCOL_GCONSOLE};
use kdx_proto::msg::admin::{
    Account, AccountClass, AccountClassIndex, AccountListEntry, AccountLogin, ChangeOwnPassword,
    DisconnectMessage, DisconnectUser, ExitTerminateProcess, ExtraServerInfo, FolderAccess,
    FolderAccessItem, GetFolderAccessList, HistoryList, HistoryRecord, MonitoredConnection,
    ProcessList, RcvBroadcast, SendBroadcast, ShutdownServer, YourAddress,
};
use kdx_proto::msg::chat::{
    ChatDeleted, ChatId, ChatInvitation, ChatInvite, ChatListEntry, ChatRecord, ChatText,
    ChatTopicChanged, ChatUserChange, ChatWindowInfo, DccAddress, JoinChat, SetChatTopic,
};
use kdx_proto::msg::dcc::Skpk;
use kdx_proto::msg::file::{
    CatalogStatus, CreateFolder, FileInfo, FileListEntry, FileSearch, FileSearchEntry,
    GenerateCatalog, LaunchFile, MoveItems, MoveToTrash, SetFileInfo, SetVolumeInfo, VolumeInfo,
};
use kdx_proto::msg::gconsole::{Draw, DrawRecord, Key, Mouse, OpenWindow, Point, Rect};
use kdx_proto::msg::news::{
    NewsMessage, NewsMessageChange, NewsMessageId, NewsMessages, NewsgroupEntry, NewsgroupId,
    NewsgroupInfo, PostNewsMessage,
};
use kdx_proto::msg::server_info::{ServerGreeting, ServerIcon, ServerSettings};
use kdx_proto::msg::tracker::{
    GetServerList, GroupListEntry, ServerListEntry, TrackerSettings, TrackerStats,
};
use kdx_proto::msg::transfer::{
    DownloadFile, DownloadInfo, NotifySpeedLimit, UploadFile, UploadReply,
};
use kdx_proto::msg::user::{MiniUserIcon, MiniUserIconChanged, RegistrationNotice, UserDeparted};
use kdx_proto::msg::user_info::GetUserInfo;
use kdx_proto::msg::{FilePath, PrivateMessage, ServerInfo, Status, UserInfo, UserRecord};
use kdx_proto::registration::Registration;
use kdx_proto::session::{Header, Scramble, SessionCipher};
use kdx_proto::{AccountKey, MessageType};
use pcap_file::pcap::PcapReader;
use pcap_file::pcapng::{Block, PcapNgReader};
use pcap_file::DataLink;

/// Longest payload prefix to hex dump; file data can run to megabytes.
const MAX_DUMP: usize = 0x400;
/// The block type that starts a pcapng file, its Section Header Block.
const PCAPNG_MAGIC: [u8; 4] = [0x0a, 0x0d, 0x0d, 0x0a];

#[derive(Parser)]
#[command(about = "Decode KDX traffic from a packet capture")]
struct Args {
    /// pcap or pcapng file.
    capture: PathBuf,
    #[command(flatten)]
    ports: Ports,
    /// Candidate account password; repeat for several. The empty password is always tried.
    #[arg(long = "password", short)]
    passwords: Vec<String>,
    /// Write each connection's reassembled streams to DIR as `<source port>.c2s.bin` and `.s2c.bin`.
    #[arg(long, value_name = "DIR")]
    export: Option<PathBuf>,
    /// After each payload, say whether its `kdx-proto` codec re-encodes it byte for byte.
    #[arg(long)]
    audit: bool,
    /// Print only a fenced inventory: one line per hello, proof, message and
    /// registration, in frame order, as the capture notes carry it.
    #[arg(long)]
    inventory: bool,
}

/// The ports the capture's programs listen on.
#[derive(clap::Args)]
struct Ports {
    /// Client port, where a client connects to another client (DCC).
    #[arg(long, default_value_t = 10600)]
    client_port: u16,
    /// Server port, where a client connects to a server.
    #[arg(long, default_value_t = 10700)]
    server_port: u16,
    /// Tracker port, where a client connects to a tracker and a server sends registrations.
    #[arg(long, default_value_t = 10800)]
    tracker_port: u16,
    /// GConsole port, where a client connects to a GConsole peer.
    #[arg(long, default_value_t = 10900)]
    gconsole_port: u16,
}

impl Ports {
    /// Each TCP port with the name of the connections to it, in port order.
    const fn tcp(&self) -> [(u16, &'static str); 4] {
        [
            (self.client_port, "DCC connection"),
            (self.server_port, "server connection"),
            (self.tracker_port, "tracker connection"),
            (self.gconsole_port, "GConsole connection"),
        ]
    }

    /// The name of connections to `port`, or `None` if no program listens on it.
    fn kind(&self, port: u16) -> Option<&'static str> {
        self.tcp()
            .into_iter()
            .find(|&(p, _)| p == port)
            .map(|(_, kind)| kind)
    }

    /// Whether a program listens on TCP `port`.
    fn contains(&self, port: u16) -> bool {
        self.kind(port).is_some()
    }
}

impl std::fmt::Display for Ports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [(a, _), (b, _), (c, _), (d, _)] = self.tcp();
        write!(f, "{a}, {b}, {c}, or {d}")
    }
}

/// One captured frame, numbered from 1 as in Wireshark.
struct Frame {
    number: usize,
    link: DataLink,
    data: Vec<u8>,
}

/// A TCP segment with payload.
struct Segment {
    frame: usize,
    seq: u32,
    payload: Vec<u8>,
}

/// One direction of a TCP connection.
#[derive(Default)]
struct Flow {
    isn: Option<u32>,
    segments: Vec<Segment>,
}

/// A reassembled byte stream and the frame that carried each byte range.
struct Stream {
    data: Vec<u8>,
    /// `(start offset, frame number)`, sorted by offset.
    frames: Vec<(usize, usize)>,
}

impl Stream {
    fn frame_at(&self, offset: usize) -> usize {
        let i = self.frames.partition_point(|&(start, _)| start <= offset);
        self.frames[i.saturating_sub(1)].1
    }

    /// The first frame of the stream, if it carried any bytes.
    fn first_frame(&self) -> Option<usize> {
        self.frames.first().map(|&(_, frame)| frame)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Dir {
    ClientToServer,
    ServerToClient,
}

impl std::fmt::Display for Dir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ClientToServer => "C->S",
            Self::ServerToClient => "S->C",
        })
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let frames = read_frames(&args.capture)?;

    let ports = &args.ports;
    let mut connections: BTreeMap<(SocketAddr, SocketAddr), [Flow; 2]> = BTreeMap::new();
    let mut registrations = 0;
    let mut inventory: Vec<(usize, usize, String)> = Vec::new();
    for frame in &frames {
        let (src, dst, tcp) = match parse_transport(frame) {
            Some((src, dst, Transport::Udp(payload))) if dst.port() == ports.tracker_port => {
                registrations += 1;
                if args.inventory {
                    inventory.push((
                        frame.number,
                        0,
                        format!("{}  C->T  {src} -> {dst}  UDP registration", frame.number),
                    ));
                } else {
                    print!("{}", registration(frame.number, src, dst, &payload));
                }
                continue;
            }
            Some((src, dst, Transport::Tcp(tcp))) => (src, dst, tcp),
            _ => continue,
        };
        let (key, dir) = if ports.contains(dst.port()) {
            ((src, dst), Dir::ClientToServer)
        } else if ports.contains(src.port()) {
            ((dst, src), Dir::ServerToClient)
        } else {
            continue;
        };
        let flow = &mut connections.entry(key).or_default()[dir as usize];
        if tcp.syn {
            flow.isn = Some(tcp.seq);
        }
        if !tcp.payload.is_empty() {
            flow.segments.push(Segment {
                frame: frame.number,
                seq: tcp.seq,
                payload: tcp.payload,
            });
        }
    }

    let mut keys = vec![("empty password".to_string(), AccountKey::EMPTY_PASSWORD)];
    for (i, password) in args.passwords.iter().enumerate() {
        keys.push((
            format!("--password #{}", i + 1),
            AccountKey::from_password(password.as_bytes()),
        ));
    }

    if registrations > 0 && !args.inventory {
        println!();
    }
    if connections.is_empty() && !args.inventory {
        println!("no TCP connections on port {ports}");
    }
    let mut pending = Vec::new();
    for ((client, server), [c2s, s2c]) in &connections {
        let streams = [reassemble(c2s), reassemble(s2c)];
        if let Some(dir) = &args.export {
            for (stream, suffix) in streams.iter().zip(["c2s", "s2c"]) {
                let path = dir.join(format!("{}.{suffix}.bin", client.port()));
                std::fs::write(&path, &stream.data)
                    .with_context(|| format!("writing {}", path.display()))?;
            }
        }
        let kind = ports
            .kind(server.port())
            .expect("each connection is to a listening port");
        pending.push((
            format!("{kind} {client} -> {server}\n"),
            streams,
            None,
            format!("{client} -> {server}"),
        ));
    }

    // Transfer and DCC secondary connections use a key from another connection's
    // 105 Server Info or 117 SKPK, so retry until no new key turns up.
    loop {
        let mut found = Vec::new();
        for (_, streams, output, _) in pending.iter_mut().filter(|(_, _, o, _)| o.is_none()) {
            let mut items = Vec::new();
            if let Some(new_keys) = dissect(streams, &keys, args.audit, &mut items) {
                found.extend(new_keys);
                *output = Some(items);
            }
        }
        if found.is_empty() {
            break;
        }
        keys.extend(found);
    }

    for (index, (title, streams, output, conn)) in pending.into_iter().enumerate() {
        let items = output.unwrap_or_else(|| {
            let mut items = Vec::new();
            dissect(&streams, &keys, args.audit, &mut items);
            let (frame, dir) = items
                .last()
                .map_or_else(|| (0, Dir::ClientToServer), |item| (item.frame, item.dir));
            items.push(Item {
                frame,
                dir,
                what: What::Stopped(
                    "no candidate key matches the client's proof; try --password".to_owned(),
                ),
                detail: String::new(),
            });
            items
        });
        if args.inventory {
            inventory.extend(items.iter().filter_map(|item| {
                let what = item.inventory()?;
                Some((
                    item.frame,
                    index + 1,
                    format!("{}  {}  {conn}  {what}", item.frame, item.dir),
                ))
            }));
        } else {
            let mut out = title;
            for item in &items {
                item.write_text(&mut out);
            }
            println!("{out}");
        }
    }
    if args.inventory {
        inventory.sort_by_key(|(frame, flow, _)| (*frame, *flow));
        println!("```");
        for (_, _, line) in inventory {
            println!("{line}");
        }
        println!("```");
    }
    Ok(())
}

/// One line of a connection's dissection: what it is for `--inventory`, and the lines
/// that follow it in the full output.
struct Item {
    frame: usize,
    dir: Dir,
    what: What,
    /// The summary, audit and dump lines under the item in the full output.
    detail: String,
}

enum What {
    Hello(String),
    Proof(String),
    /// The key that matched the proofs; it has no frame of its own.
    Key(String),
    Message {
        txid: u32,
        kind: MessageType,
        reply: bool,
        len: u64,
    },
    /// The rest of one direction could not be read.
    Broken(String),
    /// The connection could not be dissected further.
    Stopped(String),
}

impl Item {
    /// The `what` column of `--inventory`, or `None` for a line it leaves out.
    fn inventory(&self) -> Option<String> {
        Some(match &self.what {
            What::Hello(_) => "hello".to_owned(),
            What::Proof(_) => "proof".to_owned(),
            What::Key(_) => return None,
            What::Message { kind, len, .. } if is_data(*kind) => {
                format!("{kind} data header, {len} bytes")
            }
            What::Message { kind, reply, .. } => {
                if *reply {
                    format!("{kind} (reply)")
                } else {
                    kind.to_string()
                }
            }
            What::Broken(why) | What::Stopped(why) => format!("stopped: {why}"),
        })
    }

    /// Appends the item's lines of the full output.
    fn write_text(&self, out: &mut String) {
        let Self { frame, dir, .. } = self;
        match &self.what {
            What::Hello(text) => writeln!(out, "  [{frame}] {dir} hello: {text}"),
            What::Proof(text) => writeln!(out, "  [{frame}] {dir} proof: {text}"),
            What::Key(text) => writeln!(out, "  key: {text}"),
            What::Message {
                txid,
                kind,
                reply,
                len,
            } => writeln!(
                out,
                "  [{frame}] {dir} txid {txid:08x} type {kind}{} len {len}",
                if *reply { " reply" } else { "" }
            ),
            What::Broken(why) => writeln!(out, "  [{frame}] {dir} {why}"),
            What::Stopped(why) => writeln!(out, "  stopped: {why}"),
        }
        .unwrap();
        out.push_str(&self.detail);
    }
}

/// Whether a header of this type opens a data stream, so its length is that of the data.
const fn is_data(kind: MessageType) -> bool {
    matches!(
        kind,
        MessageType::DOWNLOAD_FILE_DATA | MessageType::UPLOAD_FILE_DATA
    )
}

/// Adds the items of one connection to `items`, and returns the keys its 105 Server
/// Info and 117 SKPK messages carry. Returns `None` if no key matches its proof;
/// a connection that stops early ends with a [`What::Stopped`] item.
fn dissect(
    streams: &[Stream; 2],
    keys: &[(String, AccountKey)],
    audit: bool,
    items: &mut Vec<Item>,
) -> Option<Vec<(String, AccountKey)>> {
    let item = |frame, dir, what| Item {
        frame,
        dir,
        what,
        detail: String::new(),
    };
    let stop = |frame, dir, err: anyhow::Error| Item {
        frame,
        dir,
        what: What::Stopped(format!("{err:#}")),
        detail: String::new(),
    };
    let dirs = [Dir::ClientToServer, Dir::ServerToClient];
    let mut hellos = Vec::new();
    for (stream, dir) in streams.iter().zip(dirs) {
        // An empty stream has no frame; its stop goes with the other stream's first.
        let frame = stream
            .first_frame()
            .or_else(|| streams.iter().find_map(Stream::first_frame))
            .unwrap_or(0);
        let (hello, len) = match Hello::decode(&stream.data).with_context(|| format!("{dir} hello"))
        {
            Ok(decoded) => decoded,
            Err(err) => {
                items.push(stop(frame, dir, err));
                return Some(Vec::new());
            }
        };
        let text = format!(
            "sub-protocol {} version {} sub-version {:#04x} challenge {} nonce {} name {}",
            quoted(&hello.sub_protocol),
            hello.version,
            hello.sub_version,
            hello.challenge,
            hex::encode(hello.nonce),
            quoted(&hello.name)
        );
        items.push(item(frame, dir, What::Hello(text)));
        hellos.push((hello, len));
    }

    let mut proofs = Vec::new();
    for ((stream, dir), (_, hello_len)) in streams.iter().zip(dirs).zip(&hellos) {
        let frame = stream.frame_at(*hello_len);
        let proof = match Proof::decode(&stream.data[*hello_len..])
            .with_context(|| format!("{dir} proof"))
        {
            Ok(proof) => proof,
            Err(err) => {
                items.push(stop(frame, dir, err));
                return Some(Vec::new());
            }
        };
        let text = format!(
            "status {:?} auth {} response {}",
            proof.status,
            hex::encode(proof.auth),
            quoted(&proof.response)
        );
        items.push(item(frame, dir, What::Proof(text)));
        proofs.push(proof);
    }

    let server_nonce = &hellos[1].0.nonce;
    let (label, key) = keys
        .iter()
        .find(|(_, key)| proofs[0].auth == compute_auth(key, server_nonce))?;
    let server_ok = proofs[1].auth == compute_auth(key, &hellos[0].0.nonce);
    let text = format!(
        "{label} (server proof {})",
        if server_ok {
            "matches"
        } else {
            "DOES NOT match"
        }
    );
    let last = items.last().expect("the proofs are items");
    items.push(item(last.frame, last.dir, What::Key(text)));

    let scramble = if hellos[1].0.sub_protocol == SUB_PROTOCOL_GCONSOLE {
        Scramble::GConsole
    } else {
        Scramble::Kdx
    };
    let cipher = SessionCipher::new(key).with_scramble(scramble);
    let mut messages = Vec::new();
    for ((stream, dir), (_, hello_len)) in streams.iter().zip(dirs).zip(&hellos) {
        let mut at = hello_len + Proof::LEN;
        while at < stream.data.len() {
            let frame = stream.frame_at(at);
            let Some(block) = stream.data.get(at..at + Header::LEN) else {
                messages.push((
                    frame,
                    dir,
                    Err(format!("{} trailing bytes", stream.data.len() - at)),
                ));
                break;
            };
            let header = match cipher.open_data_header(block.try_into().unwrap()) {
                Ok(header) => header,
                Err(err) => {
                    messages.push((
                        frame,
                        dir,
                        Err(format!("bad header at stream offset {at}: {err}")),
                    ));
                    break;
                }
            };
            let payload = cipher.open_payload(&header, &stream.data[at + Header::LEN..]);
            match payload {
                Ok(payload) => messages.push((frame, dir, Ok((header, payload)))),
                Err(err) => {
                    messages.push((frame, dir, Err(format!("txid {:08x}: {err}", header.txid))));
                    break;
                }
            }
            at += Header::LEN + header.padded_len() as usize;
        }
    }

    messages.sort_by_key(|(frame, dir, _)| (*frame, *dir));
    let mut new_keys = Vec::new();
    for (frame, dir, message) in messages {
        match message {
            Ok((header, payload)) => {
                let mut out = String::new();
                if header.kind == MessageType::SERVER_INFO {
                    if let Ok(info) = ServerInfo::decode(&payload) {
                        new_keys.push((
                            format!("session key of user {}", info.user_id),
                            AccountKey(info.session_key),
                        ));
                    }
                }
                // A DCC peer's 117 SKPK starts with the key for secondary connections to it.
                if header.kind == MessageType::SKPK {
                    if let Ok(skpk) = Skpk::decode(&payload) {
                        new_keys.push((
                            format!("SKPK key of connection {:08x}", skpk.connection_id),
                            skpk.key,
                        ));
                    }
                }
                match summary(header.kind, &payload) {
                    Ok(Some(text)) => writeln!(out, "      = {text}").unwrap(),
                    Ok(None) => {}
                    Err(err) => writeln!(out, "      ! {err}").unwrap(),
                }
                if audit {
                    match audit::roundtrip(header.kind, &payload) {
                        audit::Outcome::Same | audit::Outcome::Undecodable => {}
                        audit::Outcome::NoCodec if payload.is_empty() => {}
                        audit::Outcome::NoCodec => writeln!(out, "      ~ no codec").unwrap(),
                        audit::Outcome::Trailing(n) => {
                            writeln!(out, "      ~ trailing: {n} bytes after the message").unwrap();
                        }
                        audit::Outcome::Mismatch(how) => {
                            writeln!(out, "      ~ mismatch: {how}").unwrap();
                        }
                    }
                }
                out.push_str(&hexdump(&payload[..payload.len().min(MAX_DUMP)], "      "));
                if payload.len() > MAX_DUMP {
                    writeln!(out, "      … {} more bytes", payload.len() - MAX_DUMP).unwrap();
                }
                items.push(Item {
                    frame,
                    dir,
                    what: What::Message {
                        txid: header.txid,
                        kind: header.kind,
                        reply: header.is_reply(),
                        len: header.len,
                    },
                    detail: out,
                });
            }
            Err(err) => items.push(item(frame, dir, What::Broken(err))),
        }
    }
    Some(new_keys)
}

/// Describes a registration datagram, or why the tracker would drop it.
fn registration(frame: usize, src: SocketAddr, dst: SocketAddr, datagram: &[u8]) -> String {
    let mut out = format!(
        "[{frame}] registration {src} -> {dst} len {}\n",
        datagram.len()
    );
    let r = match Registration::decode(datagram) {
        Ok(r) => r,
        Err(err) => {
            writeln!(out, "    ! {err}").unwrap();
            out.push_str(&hexdump(datagram, "    "));
            return out;
        }
    };
    write!(
        out,
        "    = checksum ok, flags {:#x} server id {} server port {} users {} login {} name {} description {}",
        r.flags,
        hex(&r.server_id),
        r.server_port,
        r.users,
        quoted(&r.login),
        quoted(&r.name),
        quoted(&r.description)
    )
    .unwrap();
    for (label, s) in [("string 0", &r.string0), ("string 4", &r.string4)] {
        if !s.is_empty() {
            write!(out, " {label} {}", quoted(s)).unwrap();
        }
    }
    let groups: Vec<String> = r
        .groups
        .iter()
        .filter(|g| !g.is_empty())
        .map(|g| quoted(g))
        .collect();
    write!(out, " groups [{}]", groups.join(", ")).unwrap();
    if r.padding.iter().any(|&b| b != 0) {
        write!(out, " padding {}", hex(&r.padding)).unwrap();
    }
    out.push('\n');
    out
}

/// Describes a payload whose layout `kdx_proto::msg` knows.
fn summary(kind: MessageType, payload: &[u8]) -> Result<Option<String>> {
    let user = |u: &UserRecord| {
        format!(
            "user {} {} status {} flags {:#04x} icon {} bytes info {}",
            u.user_id,
            quoted(&u.nick),
            u.status,
            u.flags,
            u.icon.len(),
            quoted(&u.info)
        )
    };
    let class = |c: &AccountClass| {
        format!(
            "class {} {} privileges {}",
            c.index,
            quoted(&c.name),
            hex(&c.privileges.encode())
        )
    };
    let history = |r: &HistoryRecord| {
        let mut text = format!(
            "time {} kind {} user {} {} login {} from {}",
            r.time,
            r.kind,
            r.user_id,
            quoted(&r.nick),
            quoted(&r.login),
            quoted(&r.address)
        );
        if !r.detail.is_empty() {
            text += &format!(" detail {}", quoted(&r.detail));
        }
        if !r.path.0.is_empty() {
            text += &format!(" path {}", path(&r.path));
        }
        text
    };
    let text = match kind {
        MessageType::STATUS => match Status::decode(payload)? {
            Status::Success { value } => format!("success {value:#x}"),
            Status::Error {
                code,
                request,
                module,
                line,
                extra,
                ..
            } => format!(
                "error {code:#x} for {request} at module {module:#x} line {line} extra {extra:#x}"
            ),
            Status::TrackerError { code, request } => format!("error {code:#x} for {request}"),
        },
        MessageType::SET_IDENTITY | MessageType::USER_CHANGED | MessageType::USER_JOINED => {
            user(&UserRecord::decode(payload)?.0)
        }
        MessageType::USER_LIST => UserRecord::decode_list(payload)?
            .iter()
            .map(user)
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::USER_DEPARTED => {
            let departed = UserDeparted::decode(payload)?;
            format!("user {} kind {}", departed.user_id, departed.kind)
        }
        MessageType::SERVER_INFO => {
            let info = ServerInfo::decode(payload)?;
            format!(
                "you are user {}, server {} version {} name {} description {}",
                info.user_id,
                info.file_transfer_port,
                info.version,
                quoted(&info.name),
                quoted(&info.description)
            )
        }
        MessageType::SERVER_ICON => format!("{} bytes", ServerIcon::decode(payload)?.0.len()),
        MessageType::SERVER_GREETING => quoted(&ServerGreeting::decode(payload)?.text),
        MessageType::SET_MINI_USER_ICON => {
            format!("status {}", MiniUserIcon::decode(payload)?.status)
        }
        MessageType::MINI_USER_ICON_CHANGED => {
            let changed = MiniUserIconChanged::decode(payload)?;
            format!("user {} status {}", changed.user_id, changed.icon.status)
        }
        MessageType::UNNAMED_118 => {
            let notice = RegistrationNotice::decode(payload)?;
            format!(
                "value {} ({})",
                notice.value,
                if notice.is_registered() {
                    "registered"
                } else {
                    "unregistered"
                }
            )
        }
        MessageType::SEND_PRIVATE_MESSAGE | MessageType::INCOMING_PRIVATE_MESSAGE => {
            let message = PrivateMessage::decode(payload)?;
            format!("user {} text {}", message.user_id, quoted(&message.text))
        }
        MessageType::GET_FILE_LIST | MessageType::GET_FILE_FOLDER_INFO => {
            path(&FilePath::decode(payload)?)
        }
        MessageType::DISCONNECT_USER => {
            let request = DisconnectUser::decode(payload)?;
            format!(
                "user {} ban {} s options {:#x} message {}",
                request.user_id,
                request.ban_seconds,
                request.options,
                quoted(&request.message)
            )
        }
        MessageType::DISCONNECT_MESSAGE => {
            let notice = DisconnectMessage::decode(payload)?;
            format!(
                "from user {} {} flags {:#x} message {}",
                notice.user_id,
                quoted(&notice.name),
                notice.flags,
                quoted(&notice.message)
            )
        }
        MessageType::GET_USER_INFO => format!("user {}", GetUserInfo::decode(payload)?.user_id),
        MessageType::USER_INFO => {
            let info = UserInfo::decode(payload)?;
            format!(
                "user {} {} login {} from {}",
                info.user_id,
                quoted(&info.nick),
                quoted(&info.login),
                quoted(&info.address)
            )
        }
        MessageType::DELETE_CHAT
        | MessageType::LEAVE_CHAT
        | MessageType::GET_CHAT
        | MessageType::GET_CHAT_DCC_ADDRESSES => format!("chat {}", ChatId::decode(payload)?.0),
        MessageType::SEND_BROADCAST_MESSAGE => {
            let broadcast = SendBroadcast::decode(payload)?;
            format!(
                "value {:#x} text {}",
                broadcast.value_2,
                quoted(&broadcast.text)
            )
        }
        MessageType::RCV_BROADCAST_MESSAGE => {
            let broadcast = RcvBroadcast::decode(payload)?;
            format!(
                "from user {} value {:#x} text {}",
                broadcast.user_id,
                broadcast.value_0e,
                quoted(&broadcast.text)
            )
        }
        MessageType::SHUTDOWN_SERVER => {
            let request = ShutdownServer::decode(payload)?;
            format!(
                "mode {:#x} message {}",
                request.mode,
                quoted(&request.message)
            )
        }
        MessageType::JOIN_CHAT => {
            let join = JoinChat::decode(payload)?;
            format!("chat {} key {:#x}", join.chat_id, join.key)
        }
        MessageType::CHAT_WINDOW_INFO | MessageType::CREATE_PRIVATE_CHAT_REPLY => {
            let window = ChatWindowInfo::decode(payload)?;
            format!(
                "chat {} {} members {:?}",
                window.chat_id,
                quoted(&window.name),
                window.members
            )
        }
        MessageType::CHAT_USER_JOINED | MessageType::CHAT_USER_DEPARTED => {
            let change = ChatUserChange::decode(payload)?;
            format!("chat {} user {}", change.chat_id, change.user_id)
        }
        MessageType::SEND_CHAT_TEXT | MessageType::RECEIVE_CHAT_TEXT => {
            let chat = ChatText::decode(payload)?;
            format!(
                "chat {} user {} text {}",
                chat.chat_id,
                chat.user_id,
                quoted(&chat.text)
            )
        }
        MessageType::SET_CHAT_TOPIC => {
            let set = SetChatTopic::decode(payload)?;
            format!("chat {} topic {}", set.chat_id, quoted(&set.topic))
        }
        MessageType::CHAT_TOPIC_CHANGED => {
            let topic = ChatTopicChanged::decode(payload)?;
            format!(
                "chat {} topic {} by {} {}",
                topic.chat_id,
                quoted(&topic.topic),
                topic.user_id,
                quoted(&topic.nick)
            )
        }
        MessageType::CHAT_INVITE => {
            let invite = ChatInvite::decode(payload)?;
            format!(
                "chat {} users {:?} message {}",
                invite.chat_id,
                invite.user_ids,
                quoted(&invite.message)
            )
        }
        MessageType::CHAT_INVITATION => {
            let invitation = ChatInvitation::decode(payload)?;
            format!(
                "chat {} {} key {:#x} from user {} message {}",
                invitation.chat_id,
                quoted(&invitation.name),
                invitation.key,
                invitation.user_id,
                quoted(&invitation.message)
            )
        }
        MessageType::CHAT_LIST => ChatListEntry::decode_list(payload)?
            .iter()
            .map(|c| {
                format!(
                    "chat {} {} ({} members)",
                    c.chat_id,
                    quoted(&c.name),
                    c.member_count
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::CHAT_DCC_ADDRESSES => DccAddress::decode_list(payload)?
            .iter()
            .map(|d| format!("user {} {}", d.user_id, quoted(&d.address)))
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::CREATE_CHAT | MessageType::CHAT_INFO | MessageType::SET_CHAT => {
            let chat = ChatRecord::decode(payload)?;
            format!(
                "chat {} {} {} flags {:#x}",
                chat.chat_id,
                quoted(&chat.name),
                quoted(&chat.description),
                chat.flags
            )
        }
        MessageType::CHAT_DELETED => {
            let deleted = ChatDeleted::decode(payload)?;
            format!("chat {} by user {}", deleted.chat_id, deleted.user_id)
        }
        MessageType::FILE_LIST => FileListEntry::decode_list(payload)?
            .iter()
            .map(|e| {
                if e.is_folder() {
                    format!("{}/", quoted(&e.name))
                } else {
                    format!("{} {} bytes", quoted(&e.name), e.size)
                }
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::FILE_FOLDER_INFO => {
            let info = FileInfo::decode(payload)?;
            format!(
                "{} kind {} size {}",
                quoted(&info.name),
                quoted(&info.kind),
                info.size
            )
        }
        MessageType::CREATE_FOLDER => {
            let create = CreateFolder::decode(payload)?;
            format!(
                "{} in {} access {} owner {}",
                quoted(&create.name),
                path(&create.path),
                quoted(&create.access),
                quoted(&create.owner)
            )
        }
        MessageType::CREATE_ALIAS | MessageType::MOVE_FILE_FOLDER => {
            let request = MoveItems::decode(payload)?;
            format!(
                "{} from {} to {}",
                names(&request.names),
                path(&request.source),
                path(&request.destination)
            )
        }
        MessageType::MOVE_TO_TRASH => {
            let request = MoveToTrash::decode(payload)?;
            format!("{} in {}", names(&request.names), path(&request.folder))
        }
        MessageType::SET_FILE_FOLDER_INFO => {
            let set = SetFileInfo::decode(payload)?;
            format!(
                "{} flags {:#x} name {}",
                path(&set.path),
                set.flags,
                quoted(&set.name)
            )
        }
        MessageType::VOLUME_INFO => {
            let volume = VolumeInfo::decode(payload)?;
            format!(
                "{} format {} comments {} disk type {} icon {:#x} flags {:#x} of {:#x}",
                quoted(&volume.name),
                quoted(&volume.format),
                quoted(&volume.comments),
                volume.disk_type,
                volume.icon,
                volume.flags,
                volume.flags_mask
            )
        }
        MessageType::SET_VOLUME_INFO => {
            let set = SetVolumeInfo::decode(payload)?;
            format!(
                "{} flags {:#x} new name {} comments {}",
                quoted(&set.name),
                set.flags,
                quoted(&set.new_name),
                quoted(&set.comments)
            )
        }
        MessageType::DOWNLOAD_FILE => {
            let request = DownloadFile::decode(payload)?;
            format!(
                "{} from {} options {:#x}",
                path(&request.path),
                request.data_offset,
                request.options
            )
        }
        MessageType::DOWNLOAD_FILE_REPLY => {
            let info = DownloadInfo::decode(payload)?;
            format!(
                "{} data {} bytes rsrc {} bytes",
                quoted(&info.strings.name),
                info.data_size,
                info.rsrc_size
            )
        }
        MessageType::UPLOAD_FILE => {
            let request = UploadFile::decode(payload)?;
            format!(
                "{} into {} data {} bytes options {:#x}",
                quoted(&request.strings.name),
                path(&request.folder),
                request.data_size,
                request.options
            )
        }
        MessageType::UPLOAD_FILE_REPLY => {
            let reply = UploadReply::decode(payload)?;
            format!("send data from {}", reply.data_offset)
        }
        MessageType::LAUNCH_FILE => path(&LaunchFile::decode(payload)?.path),
        MessageType::GENERATE_CATALOG => {
            let catalog = GenerateCatalog::decode(payload)?;
            if catalog.flags & GenerateCatalog::CANCEL != 0 {
                "cancel".to_owned()
            } else {
                format!("start, flags {:#x}", catalog.flags)
            }
        }
        MessageType::GENERATE_CATALOG_STATUS => {
            let status = CatalogStatus::decode(payload)?;
            let done = if status.is_done() { ", done" } else { "" };
            format!("{} items{done}", status.items)
        }
        MessageType::FILE_SEARCH => {
            format!("query {}", quoted(&FileSearch::decode(payload)?.query))
        }
        MessageType::FILE_SEARCH_REPLY => FileSearchEntry::decode_list(payload)?
            .iter()
            .map(|e| format!("{} {} bytes", path(&e.path), e.size))
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::NOTIFY_SPEED_LIMIT => format!(
            "{} B/s",
            NotifySpeedLimit::decode(payload)?.bytes_per_second
        ),
        MessageType::NEWSGROUP_LIST => NewsgroupEntry::decode_list(payload)?
            .iter()
            .map(|g| {
                format!(
                    "group {} {} ({} messages)",
                    g.group_id,
                    quoted(&g.name),
                    g.message_count
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::DELETE_NEWSGROUP
        | MessageType::GET_NEWSGROUP
        | MessageType::GET_NEWS_MESSAGES => format!("group {}", NewsgroupId::decode(payload)?.0),
        MessageType::GET_NEWS_MESSAGE | MessageType::DELETE_NEWS_MESSAGE => {
            let id = NewsMessageId::decode(payload)?;
            format!("group {} message {}", id.group_id, id.message_id)
        }
        MessageType::NEWS_MESSAGE => {
            let (m, _) = NewsMessage::decode(payload)?;
            format!(
                "group {} message {} {} by {} login {}, {} bytes",
                m.group_id,
                m.message_id,
                quoted(&m.subject),
                quoted(&m.poster),
                quoted(&m.login),
                m.body.len()
            )
        }
        MessageType::POST_NEWS_MESSAGE => {
            let post = PostNewsMessage::decode(payload)?;
            format!(
                "group {} subject {} body {}",
                post.group_id,
                quoted(&post.subject),
                quoted(&post.body)
            )
        }
        MessageType::NEWS_MESSAGE_POSTED | MessageType::NEWS_MESSAGE_DELETED => {
            let change = NewsMessageChange::decode(payload)?;
            format!(
                "group {} message {}, {} messages now",
                change.group_id, change.message_id, change.message_count
            )
        }
        MessageType::NEWS_MESSAGES => {
            let news = NewsMessages::decode(payload)?;
            let subjects: Vec<String> = news
                .messages
                .iter()
                .map(|m| {
                    format!(
                        "{} {} by {}",
                        m.message_id,
                        quoted(&m.subject),
                        quoted(&m.poster)
                    )
                })
                .collect();
            format!(
                "group {} permissions {:#x}: {}",
                news.group_id,
                news.permissions,
                subjects.join("; ")
            )
        }
        MessageType::CREATE_NEWSGROUP
        | MessageType::NEWSGROUP_INFO
        | MessageType::SET_NEWSGROUP => {
            let group = NewsgroupInfo::decode(payload)?;
            format!(
                "group {} {} ({} messages, limit {} KiB) read {:#010x} post {:#010x}",
                group.group_id,
                quoted(&group.name),
                group.message_count,
                group.size_limit_kib,
                group.read_classes,
                group.post_classes
            )
        }
        MessageType::EXTRA_SERVER_INFO => {
            let info = ExtraServerInfo::decode(payload)?;
            format!("uptime {} s, os {}", info.uptime, quoted(&info.os))
        }
        MessageType::SERVER_SETTINGS_INFO | MessageType::SET_SERVER_SETTINGS => {
            let settings = ServerSettings::decode(payload)?;
            format!(
                "version {} name {} greeting {} ({}) speed limit {} B/s icon {} bytes",
                settings.version,
                quoted(settings.name()),
                settings
                    .greeting()
                    .map_or_else(|| "none".to_owned(), |g| quoted(&g.text)),
                if settings.greeting_enabled() {
                    "enabled"
                } else {
                    "disabled"
                },
                settings.speed_limit(),
                settings.icon().len()
            )
        }
        MessageType::YOUR_ADDRESS => quoted(&YourAddress::decode(payload)?.0),
        MessageType::CONNECTION_MONITOR_INFO => MonitoredConnection::decode_list(payload)?
            .iter()
            .map(|c| match c.transfer_id {
                0 => format!(
                    "user {} {} login {} from {}",
                    c.user_id,
                    quoted(&c.nick),
                    quoted(&c.login),
                    quoted(&c.address)
                ),
                id => format!(
                    "transfer {id} of user {} {}: {}/{} bytes at {} B/s, {} s left, state {:#x}",
                    c.user_id,
                    path(&c.path),
                    c.bytes_done,
                    c.bytes_total,
                    c.rate,
                    c.seconds_left,
                    c.state
                ),
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::GET_ACCOUNT_CLASS => {
            format!("class {}", AccountClassIndex::decode(payload)?.0)
        }
        MessageType::SERVER_HISTORY_JOIN_REPLY => HistoryList::decode(payload)?
            .records
            .iter()
            .map(history)
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::SERVER_HISTORY_ADDED => history(&HistoryRecord::decode_added(payload)?),
        MessageType::ACCOUNT_CLASS_INFO => class(&AccountClass::decode_info(payload)?),
        MessageType::SET_ACCOUNT_CLASS => class(&AccountClass::decode_set(payload)?),
        MessageType::ACCOUNT_CLASS_LIST => AccountClass::decode_list(payload)?
            .iter()
            .map(class)
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::ACCOUNT_INFO | MessageType::CREATE_ACCOUNT | MessageType::SET_ACCOUNT => {
            let account = Account::decode(payload)?;
            // The key is the account's secret; show only whether one is set.
            let key = if account.key == [0; 32] {
                "none"
            } else if kind == MessageType::ACCOUNT_INFO {
                "flag set"
            } else {
                "given"
            };
            format!(
                "login {} name {} class {} key {key} editor {} privileges {} of {}",
                quoted(&account.login),
                quoted(&account.name),
                account.class_index,
                quoted(&account.editor),
                hex(&account.privileges.encode()),
                hex(&account.privilege_mask.encode())
            )
        }
        MessageType::GET_ACCOUNT | MessageType::DELETE_ACCOUNT | MessageType::ACCOUNT_DELETED => {
            format!("login {}", quoted(&AccountLogin::decode(payload)?.0))
        }
        MessageType::CHANGE_OWN_PASSWORD => {
            format!(
                "new key, {} bytes",
                ChangeOwnPassword::decode(payload)?.0 .0.len()
            )
        }
        MessageType::ACCOUNT_LIST => AccountListEntry::decode_list(payload)?
            .iter()
            .map(|a| {
                format!(
                    "login {} name {} class {}",
                    quoted(&a.login),
                    quoted(&a.name),
                    a.class_index
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::PROCESS_LIST => ProcessList::decode(payload)?
            .processes
            .iter()
            .map(|p| {
                format!(
                    "pid {} user {} {}",
                    p.pid,
                    quoted(&p.user),
                    quoted(&p.command)
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::EXIT_TERMINATE_PROCESS => {
            let request = ExitTerminateProcess::decode(payload)?;
            format!("pid {} flags {:#x}", request.pid, request.flags)
        }
        MessageType::FOLDER_ACCESS_LIST => FolderAccessItem::decode_list(payload)?
            .iter()
            .map(|i| {
                format!(
                    "item {} icon {:#x} flags {:#x} {}",
                    quoted(&i.name),
                    i.icon,
                    i.flags,
                    quoted(&i.description)
                )
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::GET_FOLDER_ACCESS_LIST => GetFolderAccessList::decode(payload)?
            .flags
            .map_or_else(String::new, |flags| format!("flags {flags:#010x}")),
        MessageType::DELETE_FOLDER_ACCESS
        | MessageType::FOLDER_ACCESS_DELETED
        | MessageType::GET_FOLDER_ACCESS => format!("item {}", quoted(payload)),
        MessageType::CREATE_FOLDER_ACCESS
        | MessageType::FOLDER_ACCESS_INFO
        | MessageType::SET_FOLDER_ACCESS => {
            let item = FolderAccess::decode(payload)?;
            let mut text = format!(
                "item {} owner {} icon {:#x} flags {:#x} {}",
                quoted(&item.name),
                quoted(&item.owner),
                item.icon,
                item.flags,
                quoted(&item.description)
            );
            if !item.current_name.is_empty() {
                write!(text, " was {}", quoted(&item.current_name))?;
            }
            text
        }
        MessageType::TRACKER_GROUP_LIST => GroupListEntry::decode_list(payload)?
            .iter()
            .map(|g| {
                let mut text = format!("{} ({} servers)", quoted(&g.name), g.servers);
                if !g.description.is_empty() {
                    write!(text, " {}", quoted(&g.description)).unwrap();
                }
                text
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::GET_TRACKER_SERVER_LIST => {
            format!("group {}", quoted(&GetServerList::decode(payload)?.group))
        }
        MessageType::TRACKER_SERVER_LIST if payload.is_empty() => String::new(),
        MessageType::TRACKER_SERVER_LIST => ServerListEntry::decode_list(payload)?
            .iter()
            .map(|s| {
                let mut text = format!(
                    "{} {} at {} users {} flags {:#x} first seen {}",
                    quoted(&s.name),
                    quoted(&s.description),
                    s.socket_addr(),
                    s.users,
                    s.flags,
                    time_1900(s.first_seen)
                );
                if !s.extra.is_empty() {
                    write!(text, " extra {}", hex(&s.extra)).unwrap();
                }
                text
            })
            .collect::<Vec<_>>()
            .join("; "),
        MessageType::TRACKERSERV_SETTINGS_INFO | MessageType::SET_TRACKERSERV_SETTINGS => {
            tracker_settings(&TrackerSettings::decode(payload)?)?
        }
        MessageType::TRACKERSERV_STATISTICS => {
            let stats = TrackerStats::decode(payload)?;
            format!(
                "started {}, {} hours; {} connections accepted, {} open; {} datagrams; {} servers",
                time_1900(stats.start_time),
                stats.hours,
                stats.connections_accepted,
                stats.connections,
                stats.datagrams_received,
                stats.servers
            )
        }
        MessageType::GCONSOLE_OPEN_WINDOW => {
            let open = OpenWindow::decode(payload)?;
            format!("window {}x{} color {}", open.width, open.height, open.color)
        }
        MessageType::GCONSOLE_DRAW => Draw::decode(payload)?
            .records
            .iter()
            .map(draw_record)
            .collect::<Vec<_>>()
            .join("\n      = "),
        MessageType::GCONSOLE_KEY => {
            let key = Key::decode(payload)?;
            let action = match key.kind {
                1 => "down",
                2 => "up",
                _ => "kind",
            };
            let mut text = format!(
                "key {action} usage {:#04x} character {:#x} modifiers {:#x} time {}",
                key.usage, key.character, key.modifiers, key.time
            );
            if !matches!(key.kind, 1 | 2) {
                write!(text, " kind {}", key.kind).unwrap();
            }
            if key.value_0f != 0 {
                write!(text, " byte 0x0f {:#04x}", key.value_0f).unwrap();
            }
            text
        }
        MessageType::GCONSOLE_MOUSE => {
            let mouse = Mouse::decode(payload)?;
            let action = match mouse.kind {
                5 => "down".to_owned(),
                6 => "up".to_owned(),
                10 => format!("wheel {}", mouse.wheel),
                kind => format!("kind {kind}"),
            };
            let mut text = format!(
                "mouse {action} button {} at ({}, {}) time {}",
                mouse.button, mouse.x, mouse.y, mouse.time
            );
            if mouse.value_04 != 0 {
                write!(text, " value {:#x}", mouse.value_04).unwrap();
            }
            text
        }
        _ => return Ok(None),
    };
    if text.is_empty() {
        return Ok(Some("(empty)".to_owned()));
    }
    Ok(Some(text))
}

/// Describes one record of 4001.
fn draw_record(record: &DrawRecord) -> String {
    let point = |p: &Point| format!("({}, {})", p.x, p.y);
    let rect = |r: &Rect| format!("({}, {})-({}, {})", r.left, r.top, r.right, r.bottom);
    match record {
        DrawRecord::Create {
            rect: r,
            value_08,
            id,
            flags,
            value_10,
            object_type,
            value_13,
        } => format!(
            "create object {id} at {} flags {flags:#06x} type {object_type} values {value_08:#x} {value_10:#x} {value_13:#x}",
            rect(r)
        ),
        DrawRecord::Delete { id } => format!("delete object {id}"),
        DrawRecord::Move { id, to } => format!("move object {id} to {}", point(to)),
        DrawRecord::Fill {
            id,
            value_02,
            rect: r,
            color,
        } => format!("object {id}: fill {} {color} value {value_02}", rect(r)),
        DrawRecord::Gradient {
            id,
            value_02,
            rect: r,
            from,
            to,
        } => format!(
            "object {id}: gradient {} {from} to {to} value {value_02}",
            rect(r)
        ),
        DrawRecord::Frame {
            id,
            width,
            rect: r,
            color,
        } => format!("object {id}: frame {} {color} width {width}", rect(r)),
        DrawRecord::Pixel {
            id,
            value_02,
            at,
            color,
        } => format!("object {id}: pixel {} {color} value {value_02}", point(at)),
        DrawRecord::Line {
            id,
            value_02,
            width,
            from,
            to,
            color,
        } => format!(
            "object {id}: line {} to {} {color} width {width} value {value_02}",
            point(from),
            point(to)
        ),
        DrawRecord::Text {
            kind,
            id,
            value_02,
            rect: r,
            value_0c,
            text,
        } => format!(
            "object {id}: text ({kind}) {} {} value {value_02} {}",
            rect(r),
            quoted(text),
            hex(value_0c)
        ),
        DrawRecord::Polygon {
            id,
            value_02,
            color,
            origin,
            points,
        } => format!(
            "object {id}: polygon {color} at {} [{}] value {value_02}",
            point(origin),
            points.iter().map(point).collect::<Vec<_>>().join(", ")
        ),
        DrawRecord::FloodFill {
            id,
            value_02,
            at,
            color,
        } => format!("object {id}: flood fill {} {color} value {value_02}", point(at)),
        DrawRecord::Copy {
            id,
            value_02,
            to,
            from,
            width,
            height,
        } => format!(
            "object {id}: copy {width}x{height} from {} to {} value {value_02}",
            point(from),
            point(to)
        ),
        DrawRecord::Other { kind, body } => format!("kind {kind} {}", hex(body)),
    }
}

/// Describes the sections of 711 or 712 that the tracker reads.
fn tracker_settings(settings: &TrackerSettings) -> Result<String> {
    let mut parts = vec![format!(
        "version {} present {}",
        settings.version,
        hex(&settings.present)
    )];
    if let Some(general) = settings.general()? {
        parts.push(format!(
            "name {} description {} tracker port {} flags {:#x}",
            quoted(&general.name),
            quoted(&general.description),
            general.tracker_port,
            general.flags
        ));
    }
    if let Some(groups) = settings.groups()? {
        let groups: Vec<String> = groups
            .iter()
            .map(|g| {
                format!(
                    "{} {} flags {:#x}",
                    quoted(&g.name),
                    quoted(&g.description),
                    g.flags
                )
            })
            .collect();
        parts.push(format!("groups [{}]", groups.join(", ")));
    }
    if let Some(greeting) = settings.greeting()? {
        parts.push(format!("greeting {}", quoted(&greeting.text)));
    }
    if let Some(admin) = settings.admin()? {
        // The key is the admin's secret; show only whether one is set.
        let key = if admin.key.is_some() { "given" } else { "none" };
        parts.push(format!("admin {} key {key}", quoted(&admin.login)));
    }
    Ok(parts.join("; "))
}

fn read_frames(path: &PathBuf) -> Result<Vec<Frame>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut frames = Vec::new();
    if bytes.starts_with(&PCAPNG_MAGIC) {
        let mut reader = PcapNgReader::new(&bytes[..])?;
        let mut links = Vec::new();
        while let Some(block) = reader.next_block() {
            let (interface, data) = match block? {
                Block::InterfaceDescription(idb) => {
                    links.push(idb.linktype);
                    continue;
                }
                Block::EnhancedPacket(epb) => (epb.interface_id as usize, epb.data.into_owned()),
                Block::SimplePacket(spb) => (0, spb.data.into_owned()),
                Block::Packet(pb) => (usize::from(pb.interface_id), pb.data.into_owned()),
                _ => continue,
            };
            let link = *links
                .get(interface)
                .context("packet before its interface description")?;
            frames.push(Frame {
                number: frames.len() + 1,
                link,
                data,
            });
        }
    } else {
        let mut reader = PcapReader::new(&bytes[..])?;
        let link = reader.header().datalink;
        while let Some(packet) = reader.next_packet() {
            frames.push(Frame {
                number: frames.len() + 1,
                link,
                data: packet?.data.into_owned(),
            });
        }
    }
    Ok(frames)
}

struct Tcp {
    seq: u32,
    syn: bool,
    payload: Vec<u8>,
}

enum Transport {
    Tcp(Tcp),
    Udp(Vec<u8>),
}

fn parse_transport(frame: &Frame) -> Option<(SocketAddr, SocketAddr, Transport)> {
    let data = &frame.data;
    let packet = match frame.link {
        DataLink::ETHERNET => SlicedPacket::from_ethernet(data),
        DataLink::LINUX_SLL => SlicedPacket::from_linux_sll(data),
        DataLink::RAW | DataLink::IPV4 | DataLink::IPV6 => SlicedPacket::from_ip(data),
        DataLink::NULL | DataLink::LOOP => SlicedPacket::from_ip(data.get(4..)?),
        _ => return None,
    }
    .ok()?;
    let (src, dst): (IpAddr, IpAddr) = match packet.net? {
        NetSlice::Ipv4(ip) => (
            ip.header().source_addr().into(),
            ip.header().destination_addr().into(),
        ),
        NetSlice::Ipv6(ip) => (
            ip.header().source_addr().into(),
            ip.header().destination_addr().into(),
        ),
        _ => return None,
    };
    match packet.transport? {
        TransportSlice::Tcp(tcp) => Some((
            SocketAddr::new(src, tcp.source_port()),
            SocketAddr::new(dst, tcp.destination_port()),
            Transport::Tcp(Tcp {
                seq: tcp.sequence_number(),
                syn: tcp.syn(),
                payload: tcp.payload().to_vec(),
            }),
        )),
        TransportSlice::Udp(udp) => Some((
            SocketAddr::new(src, udp.source_port()),
            SocketAddr::new(dst, udp.destination_port()),
            Transport::Udp(udp.payload().to_vec()),
        )),
        _ => None,
    }
}

/// Orders segments by sequence number, drops retransmitted bytes, and stops at the first gap.
fn reassemble(flow: &Flow) -> Stream {
    let mut stream = Stream {
        data: Vec::new(),
        frames: Vec::new(),
    };
    let Some(first) = flow.segments.first() else {
        return stream;
    };
    let base = flow.isn.map_or(first.seq, |isn| isn.wrapping_add(1));
    let mut segments: Vec<(usize, &Segment)> = flow
        .segments
        .iter()
        .map(|s| (s.seq.wrapping_sub(base) as usize, s))
        .filter(|&(offset, _)| offset < 1 << 31)
        .collect();
    segments.sort_by_key(|&(offset, s)| (offset, s.frame));
    for (offset, segment) in segments {
        let end = offset + segment.payload.len();
        if offset > stream.data.len() {
            break;
        }
        if end > stream.data.len() {
            stream.frames.push((stream.data.len(), segment.frame));
            stream
                .data
                .extend_from_slice(&segment.payload[stream.data.len() - offset..]);
        }
    }
    stream
}

fn path(path: &FilePath) -> String {
    let names: Vec<String> = path.0.iter().map(|n| quoted(n)).collect();
    format!("/{}", names.join("/"))
}

fn names(names: &[Vec<u8>]) -> String {
    names
        .iter()
        .map(|n| quoted(n))
        .collect::<Vec<_>>()
        .join(", ")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Formats milliseconds since 1900-01-01 as a UTC time.
fn time_1900(ms: u64) -> String {
    let (days, ms) = (ms / 86_400_000, ms % 86_400_000);
    // Civil date from days since 0000-03-01 (Howard Hinnant's algorithm).
    let days = days + 693_901;
    let (era, doe) = (days / 146_097, days % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03} UTC",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn quoted(bytes: &[u8]) -> String {
    format!("\"{}\"", bytes.escape_ascii())
}

fn hexdump(data: &[u8], indent: &str) -> String {
    let mut out = String::new();
    for (i, chunk) in data.chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| {
                if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        writeln!(
            out,
            "{indent}{:04x}  {:<47}  {ascii}",
            i * 16,
            hex.join(" ")
        )
        .unwrap();
    }
    out
}
