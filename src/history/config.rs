//! The `[history]` section of the bot's config file (spec 04, FR-4.2; spec 06, FR-6.1; spec 07,
//! FR-7.1 to FR-7.5, FR-7.10, FR-7.14, FR-7.30, FR-7.42).

use std::net::IpAddr;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::webhook::ChannelRef;

const DEFAULT_RETENTION_DAYS: u32 = 7;
/// Longest limited retention and read-back limit: 100 years.
const MAX_DAYS: u32 = 36_500;
const DEFAULT_MAX_MESSAGES: u32 = 5000;
const MAX_MAX_MESSAGES: u32 = 100_000_000;
/// Smallest size cap: below it an empty database with its indexes would already be near the cap.
const MIN_DATABASE_MB: u32 = 16;
/// In every limit of this section `0` switches the limit off.
const UNLIMITED: u32 = 0;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const DEFAULT_MAX_REQUESTERS: u8 = 8;
const DEFAULT_UNCONFIRMED_DELETION_DAYS: u32 = 30;
const MAX_UNCONFIRMED_DELETION_DAYS: u32 = 365;
const MAX_MAX_REQUESTERS: u8 = 64;
/// Addresses one answer can carry (`mumcord_p2p::MAX_CANDIDATES`).
const MAX_DIRECT_ADDRESSES: usize = mumcord_p2p::MAX_CANDIDATES;
/// The `channels` entry that stands for every channel.
pub const ALL_CHANNELS: &str = "*";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    /// Channels to record (names, paths or IDs); `"*"` records every channel.
    pub channels: Vec<ChannelRef>,
    /// Channels never recorded; wins over `channels`.
    #[serde(default)]
    pub exclude: Vec<ChannelRef>,
    /// Days a message is kept; `0` keeps messages without a time limit.
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Newest messages kept per channel; `0` keeps any number.
    #[serde(default = "default_max_messages")]
    pub max_messages_per_channel: u32,
    /// How many days back a requester may read, the same for everyone; `0` means everything
    /// the bot keeps. A limit on reading, not on keeping.
    #[serde(default)]
    pub read_back_days: u32,
    /// Size cap of the database in MiB; `0` means no cap.
    #[serde(default)]
    pub max_database_mb: u32,
    /// SQLite file; defaults to `history.sqlite3` in the bot's data directory.
    #[serde(default)]
    pub database: Option<PathBuf>,
    /// Whether the bot asks Mumcord users for the messages it missed while it was offline
    /// (spec 06, FR-6.1).
    #[serde(default = "default_backfill")]
    pub backfill: bool,
    /// Which fast links (history sync v2 over a peer-to-peer connection) the bot accepts.
    #[serde(default)]
    pub link: Link,
    /// How many people the bot serves over the fast link at the same time.
    #[serde(default = "default_max_requesters")]
    pub max_requesters: u8,
    /// Whether messages with inline pictures are recorded, the pictures stored once each.
    #[serde(default = "default_record_images")]
    pub record_images: bool,
    /// Whether the bot keeps a search index and answers `search` (FR-7.57).
    #[serde(default = "default_true")]
    pub search: bool,
    /// Days a message hidden by a deletion someone other than its author passed on is kept
    /// before its text is erased without the author's confirmation (Mumcord MB-21.8).
    #[serde(default = "default_unconfirmed_deletion_days")]
    pub unconfirmed_deletion_days: u32,
    /// `[history.direct]`: where people reach the bot directly; required with `link = "direct"`
    /// or `"both"`, ignored otherwise.
    #[serde(default)]
    pub direct: Option<DirectConfig>,
}

/// `[history.direct]`: the operator's public addresses and the UDP ports the bot answers direct
/// connections on (FR-7.14). The bot announces exactly these and never gathers its own.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectConfig {
    /// Addresses people reach the bot at, each announced with the bound port.
    pub addresses: Vec<IpAddr>,
    /// UDP port or range (`40000` or `"40000-40007"`) one attempt binds a free port of.
    pub ports: PortRange,
}

/// A UDP port range, both ends included, never port 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawPorts")]
pub struct PortRange {
    first: u16,
    last: u16,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawPorts {
    One(u16),
    Text(String),
}

impl TryFrom<RawPorts> for PortRange {
    type Error = String;

    fn try_from(raw: RawPorts) -> Result<Self, String> {
        let bad = || {
            "[history.direct] ports must be a UDP port (1 to 65535) or a range like \
             \"40000-40007\" whose first port is not above its last"
                .to_owned()
        };
        let (first, last) = match raw {
            RawPorts::One(port) => (port, port),
            RawPorts::Text(text) => {
                let port = |part: &str| part.trim().parse::<u16>().map_err(|_| bad());
                match text.split_once('-') {
                    Some((first, last)) => (port(first)?, port(last)?),
                    None => {
                        let only = port(&text)?;
                        (only, only)
                    }
                }
            }
        };
        if first == 0 || first > last {
            return Err(bad());
        }
        Ok(Self { first, last })
    }
}

impl PortRange {
    pub fn range(self) -> RangeInclusive<u16> {
        self.first..=self.last
    }
}

impl DirectConfig {
    fn validate(&self) -> Result<()> {
        if self.addresses.is_empty() {
            bail!(
                "[history.direct] addresses is empty: name the public addresses people reach the \
                 bot at"
            );
        }
        if self.addresses.len() > MAX_DIRECT_ADDRESSES {
            bail!("[history.direct] addresses can name at most {MAX_DIRECT_ADDRESSES} addresses");
        }
        if let Some(bad) = self
            .addresses
            .iter()
            .find(|a| a.is_unspecified() || a.is_multicast())
        {
            bail!(
                "[history.direct] address {bad} cannot be reached: name the bot's public address"
            );
        }
        Ok(())
    }
}

/// The fast links the bot accepts (FR-7.10). The bot never starts a connection itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    /// Plugin data (v1) only.
    Off,
    /// Through a relay on the server that allows history; needs no open port.
    #[default]
    Relay,
    /// Straight to the bot's own UDP ports (`[history.direct]`).
    Direct,
    /// Relay and direct.
    Both,
}

impl Link {
    pub fn relay(self) -> bool {
        matches!(self, Self::Relay | Self::Both)
    }

    pub fn direct(self) -> bool {
        matches!(self, Self::Direct | Self::Both)
    }
}

fn default_max_requesters() -> u8 {
    DEFAULT_MAX_REQUESTERS
}

fn default_record_images() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_unconfirmed_deletion_days() -> u32 {
    DEFAULT_UNCONFIRMED_DELETION_DAYS
}

fn default_backfill() -> bool {
    true
}

fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}

fn default_max_messages() -> u32 {
    DEFAULT_MAX_MESSAGES
}

impl HistoryConfig {
    pub fn validate(&self) -> Result<()> {
        if self.channels.is_empty() {
            bail!(
                "[history] channels is empty: list the channels to record (or \"*\" for all); \
                 nothing is recorded without it"
            );
        }
        for entry in self.channels.iter().chain(&self.exclude) {
            if let ChannelRef::Name(name) = entry
                && name.is_empty()
            {
                bail!("[history] has an empty channel name");
            }
        }
        if self.retention_days > MAX_DAYS {
            bail!("[history] retention_days must be 0 (unlimited) or 1 to {MAX_DAYS}");
        }
        if self.max_messages_per_channel > MAX_MAX_MESSAGES {
            bail!(
                "[history] max_messages_per_channel must be 0 (unlimited) or 1 to \
                 {MAX_MAX_MESSAGES}"
            );
        }
        if self.read_back_days > MAX_DAYS {
            bail!("[history] read_back_days must be 0 (everything kept) or 1 to {MAX_DAYS}");
        }
        if self.max_database_mb != UNLIMITED && self.max_database_mb < MIN_DATABASE_MB {
            bail!("[history] max_database_mb must be 0 (no cap) or at least {MIN_DATABASE_MB}");
        }
        if !(1..=MAX_UNCONFIRMED_DELETION_DAYS).contains(&self.unconfirmed_deletion_days) {
            bail!(
                "[history] unconfirmed_deletion_days must be 1 to {MAX_UNCONFIRMED_DELETION_DAYS}"
            );
        }
        if !(1..=MAX_MAX_REQUESTERS).contains(&self.max_requesters) {
            bail!("[history] max_requesters must be 1 to {MAX_MAX_REQUESTERS}");
        }
        match &self.direct {
            Some(direct) => direct.validate()?,
            // The operator's explicit addresses and ports replace the consent a Mumcord user
            // gives for direct connections (MB-5).
            None if self.link.direct() => bail!(
                "[history] link = \"direct\" or \"both\" needs a [history.direct] section with \
                 the bot's public addresses and UDP ports"
            ),
            None => {}
        }
        Ok(())
    }

    /// The direct endpoint, when direct connections are on.
    pub fn direct_endpoint(&self) -> Option<&DirectConfig> {
        self.direct.as_ref().filter(|_| self.link.direct())
    }

    /// How long a message is kept, in milliseconds; `None` without a time limit.
    pub fn retention_ms(&self) -> Option<i64> {
        days_ms(self.retention_days)
    }

    /// How many messages a channel keeps; `None` without a limit.
    pub fn max_messages(&self) -> Option<u32> {
        (self.max_messages_per_channel != UNLIMITED).then_some(self.max_messages_per_channel)
    }

    /// Messages hidden by an unconfirmed deletion before this time are erased (MB-21.8).
    pub fn unconfirmed_before(&self, now: i64) -> i64 {
        now - i64::from(self.unconfirmed_deletion_days) * DAY_MS
    }

    /// The oldest send time the bot gives anyone at `now` (FR-7.3): the read-back limit when
    /// set, else the retention when limited, else `None`.
    pub fn floor(&self, now: i64) -> Option<i64> {
        days_ms(self.read_back_days)
            .or_else(|| self.retention_ms())
            .map(|reach| now - reach)
    }

    /// The size cap of the database in bytes; `None` without a cap.
    pub fn max_database_bytes(&self) -> Option<u64> {
        (self.max_database_mb != UNLIMITED).then(|| u64::from(self.max_database_mb) * 1024 * 1024)
    }

    /// Whether `channels` holds the `"*"` entry.
    pub fn records_all(&self) -> bool {
        self.channels
            .iter()
            .any(|c| matches!(c, ChannelRef::Name(n) if n == ALL_CHANNELS))
    }

    /// The database path, in `data_dir` unless configured.
    pub fn database_path(&self, data_dir: Option<&std::path::Path>) -> PathBuf {
        match &self.database {
            Some(path) => path.clone(),
            None => data_dir
                .map_or_else(crate::cert::default_dir, std::path::Path::to_path_buf)
                .join("history.sqlite3"),
        }
    }
}

/// `days` in milliseconds; `None` for the `0` that switches a limit off.
fn days_ms(days: u32) -> Option<i64> {
    (days != UNLIMITED).then(|| i64::from(days) * DAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<HistoryConfig> {
        let config: HistoryConfig = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn defaults_and_limits() {
        let config = parse(r#"channels = ["Lobby", 2]"#).expect("minimal");
        assert_eq!(config.retention_days, 7);
        assert_eq!(config.max_messages_per_channel, 5000);
        assert_eq!(config.read_back_days, 0);
        assert_eq!(config.max_database_mb, 0);
        assert!(!config.records_all());
        assert!(config.backfill, "backfill is on unless switched off");
        let off = parse("channels = [\"Lobby\"]\nbackfill = false").expect("off");
        assert!(!off.backfill);
        assert_eq!(
            config.database_path(Some(std::path::Path::new("/data"))),
            PathBuf::from("/data/history.sqlite3")
        );
        assert!(parse(r#"channels = ["*"]"#).expect("all").records_all());
        for bad in [
            "channels = []",
            r#"channels = [""]"#,
            r#"channels = ["Lobby"]
               retention_days = 36501"#,
            r#"channels = ["Lobby"]
               retention_days = -1"#,
            r#"channels = ["Lobby"]
               retention_days = "forever""#,
            r#"channels = ["Lobby"]
               max_messages_per_channel = 100000001"#,
            r#"channels = ["Lobby"]
               read_back_days = 36501"#,
            r#"channels = ["Lobby"]
               max_database_mb = 15"#,
            r#"channels = ["Lobby"]
               max_database_mb = 1"#,
            r#"channels = ["Lobby"]
               typo = 1"#,
            "retention_days = 3",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    fn with(extra: &str) -> HistoryConfig {
        parse(&format!("channels = [\"Lobby\"]\n{extra}")).expect(extra)
    }

    #[test]
    fn zero_switches_a_limit_off_and_the_new_ranges_are_accepted() {
        let unlimited = with("retention_days = 0\nmax_messages_per_channel = 0");
        assert_eq!(unlimited.retention_ms(), None);
        assert_eq!(unlimited.max_messages(), None);
        assert_eq!(unlimited.max_database_bytes(), None);
        let largest = with(
            "retention_days = 36500\nmax_messages_per_channel = 100000000\n\
             read_back_days = 36500\nmax_database_mb = 16",
        );
        assert_eq!(largest.retention_ms(), Some(36_500 * DAY_MS));
        assert_eq!(largest.max_messages(), Some(100_000_000));
        assert_eq!(largest.max_database_bytes(), Some(16 * 1024 * 1024));
        let defaults = with("");
        assert_eq!(defaults.retention_ms(), Some(7 * DAY_MS));
        assert_eq!(defaults.max_messages(), Some(5000));
        assert_eq!(with("max_database_mb = 4096").max_database_mb, 4096);
    }

    #[test]
    fn the_floor_follows_the_read_back_limit_then_the_retention() {
        let now = 1_700_000_000_000;
        for (retention, read_back, floor) in [
            (7, 0, Some(now - 7 * DAY_MS)),
            (0, 0, None),
            (0, 14, Some(now - 14 * DAY_MS)),
            (30, 14, Some(now - 14 * DAY_MS)),
            (30, 0, Some(now - 30 * DAY_MS)),
            // The read-back limit decides alone, also when it is longer than the retention.
            (7, 30, Some(now - 30 * DAY_MS)),
        ] {
            let config = with(&format!(
                "retention_days = {retention}\nread_back_days = {read_back}"
            ));
            assert_eq!(config.floor(now), floor, "{retention} / {read_back}");
            // The count limit and the size cap never move the floor.
            let other = with(&format!(
                "retention_days = {retention}\nread_back_days = {read_back}\n\
                 max_messages_per_channel = 0\nmax_database_mb = 16"
            ));
            assert_eq!(other.floor(now), floor);
        }
    }

    #[test]
    fn the_fast_link_and_pictures_have_safe_defaults_and_ranges() {
        let defaults = with("");
        assert_eq!(defaults.link, Link::Relay);
        assert_eq!(defaults.max_requesters, 8);
        assert!(defaults.record_images);
        let set = with("link = \"off\"\nmax_requesters = 64\nrecord_images = false");
        assert_eq!(set.link, Link::Off);
        assert_eq!(set.max_requesters, 64);
        assert!(!set.record_images);
        for bad in [
            "max_requesters = 0",
            "max_requesters = 65",
            "link = \"sometimes\"",
            // Direct connections need the operator's addresses and ports.
            "link = \"direct\"",
            "link = \"both\"",
        ] {
            assert!(
                parse(&format!("channels = [\"Lobby\"]\n{bad}")).is_err(),
                "{bad}"
            );
        }
    }

    fn direct(link: &str, section: &str) -> Result<HistoryConfig> {
        parse(&format!(
            "channels = [\"Lobby\"]\nlink = \"{link}\"\n[direct]\n{section}"
        ))
    }

    #[test]
    fn direct_mode_takes_the_operators_addresses_and_ports() {
        let config = direct(
            "direct",
            "addresses = [\"203.0.113.5\", \"2001:db8::5\"]\nports = \"40000-40007\"",
        )
        .expect("direct");
        let endpoint = config.direct_endpoint().expect("direct is on");
        assert_eq!(
            endpoint.addresses,
            [
                "203.0.113.5".parse::<IpAddr>().expect("v4"),
                "2001:db8::5".parse().expect("v6")
            ]
        );
        assert_eq!(endpoint.ports.range(), 40000..=40007);
        assert!(config.link.direct() && !config.link.relay());

        let both = direct("both", "addresses = [\"127.0.0.1\"]\nports = 40000").expect("both");
        assert!(both.link.direct() && both.link.relay());
        let one = both.direct_endpoint().expect("direct is on").ports;
        assert_eq!(
            one.range(),
            40000..=40000,
            "a single port is a range of one"
        );
        let spaced = direct(
            "direct",
            "addresses = [\"127.0.0.1\"]\nports = \" 40000 - 40001 \"",
        )
        .expect("spaces around the ends");
        assert_eq!(
            spaced.direct_endpoint().expect("on").ports.range(),
            40000..=40001
        );
        assert_eq!(
            direct("direct", "addresses = [\"127.0.0.1\"]\nports = \"40000\"")
                .expect("one port as text")
                .direct_endpoint()
                .expect("on")
                .ports
                .range(),
            40000..=40000
        );
    }

    #[test]
    fn the_direct_section_is_ignored_unless_direct_mode_is_on() {
        for link in ["relay", "off"] {
            let config = direct(link, "addresses = [\"203.0.113.5\"]\nports = 40000").expect(link);
            assert!(config.direct_endpoint().is_none(), "{link}");
        }
        assert!(with("").direct_endpoint().is_none());
    }

    #[test]
    fn bad_direct_sections_are_refused() {
        for (link, section) in [
            ("direct", "addresses = []\nports = 40000"),
            ("direct", "ports = 40000"),
            ("direct", "addresses = [\"203.0.113.5\"]"),
            ("direct", "addresses = [\"0.0.0.0\"]\nports = 40000"),
            ("direct", "addresses = [\"::\"]\nports = 40000"),
            ("direct", "addresses = [\"224.0.0.1\"]\nports = 40000"),
            ("direct", "addresses = [\"bot.example.org\"]\nports = 40000"),
            ("direct", "addresses = [\"203.0.113.5\"]\nports = 0"),
            ("direct", "addresses = [\"203.0.113.5\"]\nports = 70000"),
            ("direct", "addresses = [\"203.0.113.5\"]\nports = \"0-10\""),
            (
                "direct",
                "addresses = [\"203.0.113.5\"]\nports = \"40007-40000\"",
            ),
            (
                "direct",
                "addresses = [\"203.0.113.5\"]\nports = \"40000-\"",
            ),
            ("direct", "addresses = [\"203.0.113.5\"]\nports = \"many\""),
            (
                "both",
                "addresses = [\"203.0.113.5\"]\nports = 40000\ntypo = 1",
            ),
            // Checked even while unused, so switching direct mode on later cannot fail.
            ("relay", "addresses = []\nports = 40000"),
        ] {
            assert!(direct(link, section).is_err(), "{link}: {section}");
        }
        let nine: Vec<String> = (1..=9).map(|n| format!("\"203.0.113.{n}\"")).collect();
        let section = format!("addresses = [{}]\nports = 40000", nine.join(", "));
        assert!(
            direct("direct", &section).is_err(),
            "more than one answer carries"
        );
        let eight = &nine[..8];
        let section = format!("addresses = [{}]\nports = 40000", eight.join(", "));
        assert!(direct("direct", &section).is_ok());
    }
}
