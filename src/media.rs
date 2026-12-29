use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use image::DynamicImage;

use crate::render::load_image;

const POLL_INTERVAL: Duration = Duration::from_millis(1000);
const FAST_POLL_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    PlayPause,
    Previous,
    Next,
}

impl MediaCommand {
    fn dbus_method(self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Previous => "Previous",
            Self::Next => "Next",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub bus_name: String,
    pub status: PlaybackStatus,
    pub title: String,
    pub artist: String,
    pub art_url: Option<String>,
    pub can_go_previous: bool,
    pub can_go_next: bool,
    pub can_play: bool,
    pub can_pause: bool,
}

pub struct MediaUpdate {
    pub snapshot: Option<MediaSnapshot>,
    /// `Some(Some(img))` sets a new cover, `Some(None)` clears it, `None` leaves it unchanged.
    pub artwork_change: Option<Option<DynamicImage>>,
}

enum WorkerMsg {
    Command(MediaCommand),
    Shutdown,
}

pub struct MediaWorker {
    cmd_tx: Sender<WorkerMsg>,
    update_rx: Receiver<MediaUpdate>,
}

impl MediaWorker {
    pub fn spawn(show_artwork: bool) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerMsg>();
        let (update_tx, update_rx) = mpsc::channel::<MediaUpdate>();

        thread::spawn(move || {
            let mut last_snapshot: Option<MediaSnapshot> = None;
            let mut last_art_url: Option<String> = None;
            let mut current_bus: Option<String> = None;
            let mut next_timeout = Duration::ZERO;

            loop {
                match cmd_rx.recv_timeout(next_timeout) {
                    Ok(WorkerMsg::Shutdown) => break,
                    Ok(WorkerMsg::Command(cmd)) => {
                        if let Some(ref bus) = current_bus {
                            send_mpris_command(bus, cmd);
                        } else if let Some(best) = query_best_player() {
                            send_mpris_command(&best.bus_name, cmd);
                            current_bus = Some(best.bus_name);
                        }
                        next_timeout = FAST_POLL_INTERVAL;
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }

                let snapshot = query_best_player();
                current_bus = snapshot.as_ref().map(|s| s.bus_name.clone());

                let snapshot_changed = snapshot != last_snapshot;
                let art_url = if show_artwork {
                    snapshot.as_ref().and_then(|s| s.art_url.clone())
                } else {
                    None
                };

                let artwork_change = if art_url != last_art_url {
                    let loaded = art_url.as_deref().and_then(load_artwork);
                    last_art_url = art_url;
                    Some(loaded)
                } else {
                    None
                };

                if snapshot_changed || artwork_change.is_some() {
                    last_snapshot = snapshot.clone();
                    if update_tx
                        .send(MediaUpdate {
                            snapshot,
                            artwork_change,
                        })
                        .is_err()
                    {
                        break;
                    }
                }

                next_timeout = POLL_INTERVAL;
            }
        });

        Self { cmd_tx, update_rx }
    }

    pub fn send(&self, cmd: MediaCommand) {
        let _ = self.cmd_tx.send(WorkerMsg::Command(cmd));
    }

    /// Drains queued updates and returns the latest state, preserving the most recent artwork change.
    pub fn try_recv(&self) -> Option<MediaUpdate> {
        let mut latest: Option<MediaUpdate> = None;
        while let Ok(upd) = self.update_rx.try_recv() {
            let merged_art = upd
                .artwork_change
                .or_else(|| latest.take().and_then(|prev| prev.artwork_change));
            latest = Some(MediaUpdate {
                snapshot: upd.snapshot,
                artwork_change: merged_art,
            });
        }
        latest
    }
}

impl Drop for MediaWorker {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerMsg::Shutdown);
    }
}

fn send_mpris_command(bus_name: &str, cmd: MediaCommand) {
    let _ = Command::new("busctl")
        .args([
            "--user",
            "call",
            bus_name,
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
            cmd.dbus_method(),
        ])
        .output();
}

fn query_best_player() -> Option<MediaSnapshot> {
    let list_out = Command::new("busctl")
        .args(["--user", "list", "--no-legend"])
        .output()
        .ok()?;
    if !list_out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    let players = parse_mpris_players(&stdout);
    if players.is_empty() {
        return None;
    }

    let mut snapshots = Vec::with_capacity(players.len());
    for bus_name in players {
        if let Some(snap) = query_player(&bus_name) {
            snapshots.push(snap);
        }
    }
    let mut best = pick_best_player(snapshots)?;
    if best.art_url.is_none() {
        best.art_url = query_noctalia_art_url(&best.bus_name);
    }
    Some(best)
}

/// Falls back to Noctalia's cached MPRIS state because Firefox/Zen sometimes omits
/// `mpris:artUrl` from subsequent `Get("Metadata")` polls after emitting it in a signal.
fn query_noctalia_art_url(expected_bus: &str) -> Option<String> {
    let out = Command::new("busctl")
        .args([
            "--user",
            "call",
            "dev.noctalia.Mpris",
            "/dev/noctalia/Mpris",
            "dev.noctalia.Mpris",
            "GetActivePlayer",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_noctalia_art_url(&stdout, expected_bus)
}

pub fn parse_noctalia_art_url(output: &str, expected_bus: &str) -> Option<String> {
    let mut chars = output.chars().peekable();
    if read_token(&mut chars) != "ba{sv}" {
        return None;
    }
    if read_token(&mut chars) != "true" {
        return None;
    }
    let count: usize = read_token(&mut chars).parse().ok()?;
    let mut bus_name = None;
    let mut art_url = None;

    for _ in 0..count {
        skip_ws(&mut chars);
        if chars.next() != Some('"') {
            break;
        }
        let key = read_quoted_string(&mut chars);
        let sig = read_token(&mut chars);

        match sig.as_str() {
            "s" | "o" => {
                skip_ws(&mut chars);
                if chars.next() != Some('"') {
                    break;
                }
                let val = read_quoted_string(&mut chars);
                match key.as_str() {
                    "bus_name" => bus_name = Some(val),
                    "art_url" if !val.trim().is_empty() => art_url = Some(val),
                    _ => {}
                }
            }
            "as" => {
                let len: usize = read_token(&mut chars).parse().ok()?;
                for _ in 0..len {
                    skip_ws(&mut chars);
                    if chars.next() != Some('"') {
                        return None;
                    }
                    let _ = read_quoted_string(&mut chars);
                }
            }
            _ => {
                let _ = read_token(&mut chars);
            }
        }
    }

    if bus_name.as_deref() == Some(expected_bus) {
        art_url
    } else {
        None
    }
}

fn query_player(bus_name: &str) -> Option<MediaSnapshot> {
    let out = Command::new("busctl")
        .args([
            "--user",
            "get-property",
            bus_name,
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
            "PlaybackStatus",
            "Metadata",
            "CanGoPrevious",
            "CanGoNext",
            "CanPlay",
            "CanPause",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_busctl_properties(bus_name, &stdout)
}

pub fn parse_mpris_players(busctl_list_output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in busctl_list_output.lines() {
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        if name.starts_with("org.mpris.MediaPlayer2.") && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

pub fn pick_best_player(players: Vec<MediaSnapshot>) -> Option<MediaSnapshot> {
    let mut paused: Option<MediaSnapshot> = None;
    for player in players {
        if player.title.trim().is_empty() {
            continue;
        }
        match player.status {
            PlaybackStatus::Playing => return Some(player),
            PlaybackStatus::Paused => {
                if paused.is_none() {
                    paused = Some(player);
                }
            }
            PlaybackStatus::Stopped => {}
        }
    }
    paused
}

pub fn parse_busctl_properties(bus_name: &str, output: &str) -> Option<MediaSnapshot> {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < 2 {
        return None;
    }

    let status_str = parse_first_quoted_string(lines[0])?;
    let status = match status_str.as_str() {
        "Playing" => PlaybackStatus::Playing,
        "Paused" => PlaybackStatus::Paused,
        _ => PlaybackStatus::Stopped,
    };

    let (title, artist, art_url) = parse_metadata_line(lines[1]);

    let parse_bool = |idx: usize, default: bool| -> bool {
        lines
            .get(idx)
            .and_then(|l| l.trim().strip_prefix("b "))
            .map(|v| v.trim() == "true")
            .unwrap_or(default)
    };

    Some(MediaSnapshot {
        bus_name: bus_name.to_string(),
        status,
        title,
        artist,
        art_url,
        can_go_previous: parse_bool(2, true),
        can_go_next: parse_bool(3, true),
        can_play: parse_bool(4, true),
        can_pause: parse_bool(5, true),
    })
}

fn parse_first_quoted_string(s: &str) -> Option<String> {
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            return Some(read_quoted_string(&mut chars));
        }
    }
    None
}

fn read_quoted_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                }
            }
            '"' => break,
            other => out.push(other),
        }
    }
    out
}

fn skip_ws(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.peek().is_some_and(|c| c.is_whitespace()) {
        chars.next();
    }
}

fn read_token(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    skip_ws(chars);
    let mut out = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            break;
        }
        out.push(c);
        chars.next();
    }
    out
}

fn parse_metadata_line(line: &str) -> (String, String, Option<String>) {
    let mut title = String::new();
    let mut artist = String::new();
    let mut art_url: Option<String> = None;

    let mut chars = line.chars().peekable();
    let header = read_token(&mut chars);
    if header != "a{sv}" {
        return (title, artist, art_url);
    }
    let count: usize = match read_token(&mut chars).parse() {
        Ok(n) => n,
        Err(_) => return (title, artist, art_url),
    };

    for _ in 0..count {
        skip_ws(&mut chars);
        if chars.next() != Some('"') {
            break;
        }
        let key = read_quoted_string(&mut chars);
        let sig = read_token(&mut chars);

        match sig.as_str() {
            "s" | "o" => {
                skip_ws(&mut chars);
                if chars.next() != Some('"') {
                    break;
                }
                let val = read_quoted_string(&mut chars);
                match key.as_str() {
                    "xesam:title" => title = val,
                    "mpris:artUrl" if !val.trim().is_empty() => art_url = Some(val),
                    _ => {}
                }
            }
            "as" => {
                let len: usize = match read_token(&mut chars).parse() {
                    Ok(n) => n,
                    Err(_) => break,
                };
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    skip_ws(&mut chars);
                    if chars.next() != Some('"') {
                        break;
                    }
                    items.push(read_quoted_string(&mut chars));
                }
                if key == "xesam:artist" {
                    artist = items
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                }
            }
            _ => {
                // Skip scalar value token (x, t, i, u, d, b, etc.)
                let _ = read_token(&mut chars);
            }
        }
    }

    (title, artist, art_url)
}

pub fn decode_file_url(url: &str) -> Option<PathBuf> {
    let raw = url.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            decoded.push((h << 4) | l);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let path_str = String::from_utf8(decoded).ok()?;
    Some(PathBuf::from(path_str))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn load_artwork(url: &str) -> Option<DynamicImage> {
    if url.starts_with("file://") {
        let path = decode_file_url(url)?;
        if path.exists() {
            return load_image(Path::new(&path)).ok();
        }
        return None;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let out = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "3",
                "--max-filesize",
                "5242880",
                url,
            ])
            .output()
            .ok()?;
        if !out.status.success() || out.stdout.is_empty() {
            return None;
        }
        return image::load_from_memory(&out.stdout).ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mpris_players_filters_correctly() {
        let raw = r#"
dev.noctalia.Mpris 1409 noctalia koresent :1.30 user@1000.service - -
org.mpris.MediaPlayer2.firefox.instance_1_62 2377 zen-bin koresent :1.62 user@1000.service - -
org.mpris.MediaPlayer2.spotify 3000 spotify koresent :1.90 user@1000.service - -
org.freedesktop.DBus 1 - - - - - -
"#;
        let players = parse_mpris_players(raw);
        assert_eq!(
            players,
            vec![
                "org.mpris.MediaPlayer2.firefox.instance_1_62",
                "org.mpris.MediaPlayer2.spotify",
            ]
        );
    }

    #[test]
    fn test_parse_busctl_properties_full() {
        let raw = r#"s "Playing"
a{sv} 7 "mpris:trackid" o "/org/mpris/MediaPlayer2/firefox" "xesam:title" s "Make Me a \"Memory\"" "xesam:album" s "Winelight" "xesam:artist" as 2 "Grover Washington, Jr." "Bill Withers" "mpris:artUrl" s "https://example.com/cover.jpg" "xesam:url" s "https://music.yandex.ru/track/1" "mpris:length" x 392000000
b true
b false
b true
b true
"#;
        let snap = parse_busctl_properties("org.mpris.MediaPlayer2.firefox", raw).unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert_eq!(snap.title, "Make Me a \"Memory\"");
        assert_eq!(snap.artist, "Grover Washington, Jr., Bill Withers");
        assert_eq!(
            snap.art_url.as_deref(),
            Some("https://example.com/cover.jpg")
        );
        assert!(snap.can_go_previous);
        assert!(!snap.can_go_next);
        assert!(snap.can_play);
        assert!(snap.can_pause);
    }

    #[test]
    fn test_pick_best_player_prefers_playing() {
        let paused = MediaSnapshot {
            bus_name: "p1".to_string(),
            status: PlaybackStatus::Paused,
            title: "Paused Track".to_string(),
            artist: String::new(),
            art_url: None,
            can_go_previous: true,
            can_go_next: true,
            can_play: true,
            can_pause: true,
        };
        let stopped = MediaSnapshot {
            bus_name: "p2".to_string(),
            status: PlaybackStatus::Stopped,
            title: "Stopped Track".to_string(),
            artist: String::new(),
            art_url: None,
            can_go_previous: false,
            can_go_next: false,
            can_play: false,
            can_pause: false,
        };
        let playing = MediaSnapshot {
            bus_name: "p3".to_string(),
            status: PlaybackStatus::Playing,
            title: "Active Track".to_string(),
            artist: "Artist".to_string(),
            art_url: None,
            can_go_previous: true,
            can_go_next: true,
            can_play: true,
            can_pause: true,
        };

        assert_eq!(
            pick_best_player(vec![paused.clone(), stopped.clone(), playing])
                .unwrap()
                .bus_name,
            "p3"
        );
        assert_eq!(
            pick_best_player(vec![stopped.clone(), paused])
                .unwrap()
                .bus_name,
            "p1"
        );
        assert!(pick_best_player(vec![stopped]).is_none());
    }

    #[test]
    fn test_decode_file_url() {
        assert_eq!(
            decode_file_url("file:///tmp/my%20cover%20art.jpg"),
            Some(PathBuf::from("/tmp/my cover art.jpg"))
        );
        assert_eq!(decode_file_url("https://example.com/a.jpg"), None);
    }

    #[test]
    fn test_parse_busctl_properties_invalid_and_empty() {
        assert!(parse_busctl_properties("p", "").is_none());
        assert!(parse_busctl_properties("p", "s \"Playing\"").is_none());
        let snap = parse_busctl_properties("p", "s \"Paused\"\na{sv} 0\n").unwrap();
        assert_eq!(snap.status, PlaybackStatus::Paused);
        assert!(snap.title.is_empty());
        assert!(snap.can_go_previous);
    }

    #[test]
    fn test_parse_noctalia_art_url() {
        let raw = r#"ba{sv} true 6 "album" s "Built from War" "art_url" s "file:///home/u/.config/zen/firefox-mpris/2377_249.png" "artists" as 1 "Upon A Burning Body" "bus_name" s "org.mpris.MediaPlayer2.firefox.instance_1_62" "can_play" b true "title" s "Extermination""#;
        assert_eq!(
            parse_noctalia_art_url(raw, "org.mpris.MediaPlayer2.firefox.instance_1_62").as_deref(),
            Some("file:///home/u/.config/zen/firefox-mpris/2377_249.png")
        );
        assert_eq!(
            parse_noctalia_art_url(raw, "org.mpris.MediaPlayer2.other"),
            None
        );
        assert_eq!(
            parse_noctalia_art_url(
                "ba{sv} false 0",
                "org.mpris.MediaPlayer2.firefox.instance_1_62"
            ),
            None
        );
    }
}
