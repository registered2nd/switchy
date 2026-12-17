//! Which Claude login each Claude Code process on this machine holds, so a
//! tunnel it opens to a Claude host leaves through the exit of the card whose
//! login it carries.
//!
//! Claude Code keeps the login it read from its credentials file in memory.
//! After a switch rewrites the file, a running Claude Code moves to the new
//! login at its next model request; until then its calls to Anthropic outside
//! the API address, which reach the proxy as sealed `CONNECT` tunnels, carry
//! the login its last model request carried (Claude Code 2.1.346:
//! `_runs/2026_12_14_sw419/record.md`). A model request carries the login in
//! the open, so the proxy notes, for the process that sent it, the card whose
//! login it is; a tunnel from that process to a Claude host takes that card's
//! route until a later request shows another. A Claude Code the proxy has
//! not seen a model request from holds the login of the card current when it
//! started, if it started moments before it was first seen. Otherwise, for
//! any other program, and once the held login has expired (Anthropic refuses
//! it, and Claude Code then reads the file again), tunnels take the current
//! card's route.
//!
//! A process is told by the owner of the client end of its loopback
//! connection. Windows names it for a program on Windows. For a program in
//! WSL under mirrored networking Windows has no row for that end at all, so
//! the proxy asks WSL, through a shell it keeps running there, which process
//! holds the socket (`/proc/net/tcp`, then `/proc/<pid>/fd`). Only a Claude
//! Code process is held to a login: `claude.exe` on Windows, in WSL a
//! process named `claude` or running a program of Claude Code's native
//! install; each is one session. A connection whose owner relays for others
//! (an SSH forward, a WSL or Docker relay), one whose owner cannot be found,
//! and every connection on macOS and Linux take the current card's route, as
//! before: one such owner would stand for many sessions, each holding its own
//! login.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serde_json::Value;

use crate::database::Database;
use crate::services::claude_account::{self, paths, store};

/// A process first seen within this long of its start read its login from
/// the file as it stood then: the current card's.
const FIRST_SIGHT_MS: i64 = 60 * 1000;

/// A login no card holds is looked for in the cards' stored logins at most
/// this often.
const SCAN_GAP: Duration = Duration::from_secs(10);

/// A process not heard from for this long is forgotten; every login it could
/// hold has expired by then.
const FORGET_AFTER: Duration = Duration::from_secs(9 * 60 * 60);

/// One process: its id and its start, so a reused id is another process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProcessKey {
    pub pid: u32,
    /// Start time, Unix ms; 0 when it could not be read.
    pub started_ms: i64,
    /// Whether it is Claude Code (`claude.exe`, or `claude` in WSL).
    pub claude_code: bool,
    /// Whether it runs in WSL, where `pid` is the Linux process id.
    pub in_wsl: bool,
}

impl std::fmt::Display for ProcessKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.in_wsl {
            write!(f, "WSL process {}", self.pid)
        } else {
            write!(f, "process {}", self.pid)
        }
    }
}

/// A card's login: the card, and when the access token expires (Unix ms).
#[derive(Clone, Debug, PartialEq, Eq)]
struct CardLogin {
    card: String,
    expires_at: i64,
}

struct Holder {
    /// `None`: a login no card holds, or a process seen too late to know.
    login: Option<CardLogin>,
    seen: Instant,
}

static LOGINS: Lazy<Mutex<HashMap<u64, CardLogin>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static LAST_SCAN: Mutex<Option<Instant>> = Mutex::new(None);
static HOLDERS: Lazy<Mutex<HashMap<ProcessKey, Holder>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Bumped whenever a process is seen to hold another card's login, so its
/// open tunnels check their route at once.
static CHANGED: Lazy<tokio::sync::watch::Sender<u64>> =
    Lazy::new(|| tokio::sync::watch::channel(0).0);

pub(crate) fn watch_changes() -> tokio::sync::watch::Receiver<u64> {
    CHANGED.subscribe()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn fingerprint(token: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    token.hash(&mut hasher);
    hasher.finish()
}

// ── The connection's process ────────────────────────────────────────────────

/// The client end of one accepted connection, and its process once looked up.
pub(crate) struct Client {
    peer: SocketAddr,
    local: Option<SocketAddr>,
    process: tokio::sync::OnceCell<Option<ProcessKey>>,
}

impl Client {
    pub(crate) fn new(peer: SocketAddr, local: Option<SocketAddr>) -> Self {
        Self {
            peer,
            local,
            process: tokio::sync::OnceCell::new(),
        }
    }

    /// The process on this machine, or in its WSL, that opened the connection.
    pub(crate) async fn process(&self) -> Option<ProcessKey> {
        *self
            .process
            .get_or_init(|| async {
                let local = self.local?;
                if !self.peer.ip().is_loopback() {
                    return None;
                }
                match windows_owner(self.peer, local) {
                    Some(owner) => owner,
                    // No row: the client end is in WSL.
                    None => wsl::owner_of(self.peer, local).await,
                }
            })
            .await
    }
}

/// What Windows' TCP table says of the client end (`client`) of a loopback
/// TCP connection to `server`: `None` when it has no row for it, as for a
/// WSL program's end under mirrored networking; else the process owning it,
/// when one can be named.
#[cfg(target_os = "windows")]
fn windows_owner(client: SocketAddr, server: SocketAddr) -> Option<Option<ProcessKey>> {
    use std::ffi::c_void;

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            family: u32,
            class: i32,
            reserved: u32,
        ) -> u32;
    }
    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_CONNECTIONS: i32 = 4;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const ROW: usize = 24;

    let (SocketAddr::V4(client), SocketAddr::V4(server)) = (client, server) else {
        return Some(None);
    };
    let mut size: u32 = 0;
    let mut buf: Vec<u8> = Vec::new();
    let mut filled = false;
    for _ in 0..4 {
        let table = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        let ret = unsafe {
            GetExtendedTcpTable(
                table,
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if ret == 0 && !buf.is_empty() {
            filled = true;
            break;
        }
        if ret != ERROR_INSUFFICIENT_BUFFER && ret != 0 {
            return Some(None);
        }
        buf = vec![0u8; size as usize + ROW * 16];
        size = buf.len() as u32;
    }
    if !filled {
        return Some(None);
    }
    let word = |at: usize| -> Option<u32> {
        buf.get(at..at + 4)
            .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    };
    let addr =
        |at: usize| -> Option<[u8; 4]> { buf.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]]) };
    // The port is in network order in the low 16 bits.
    let port = |at: usize| word(at).map(|w| u16::from_be(w as u16));
    let Some(rows) = word(0) else {
        return Some(None);
    };
    for i in 0..rows as usize {
        let at = 4 + i * ROW;
        if at + ROW > buf.len() {
            break;
        }
        if addr(at + 4) == Some(client.ip().octets())
            && port(at + 8) == Some(client.port())
            && addr(at + 12) == Some(server.ip().octets())
            && port(at + 16) == Some(server.port())
        {
            let pid = word(at + 20).unwrap_or(0);
            if pid <= 4 {
                return Some(None);
            }
            let (started_ms, claude_code) = process_facts(pid);
            #[cfg(test)]
            let claude_code = claude_code
                || pid == TAKEN_FOR_CLAUDE_CODE.load(std::sync::atomic::Ordering::SeqCst);
            return Some(Some(ProcessKey {
                pid,
                started_ms,
                claude_code,
                in_wsl: false,
            }));
        }
    }
    None
}

/// A process id the tests take for Claude Code's.
#[cfg(test)]
static TAKEN_FOR_CLAUDE_CODE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Elsewhere no process is named, and none is looked for in WSL.
#[cfg(not(target_os = "windows"))]
fn windows_owner(_client: SocketAddr, _server: SocketAddr) -> Option<Option<ProcessKey>> {
    Some(None)
}

/// When a process started (Unix ms; 0 when Windows will not say), and
/// whether its program is Claude Code's `claude.exe`.
#[cfg(target_os = "windows")]
fn process_facts(pid: u32) -> (i64, bool) {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            process: *mut c_void,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    /// 1601-01-01 to 1970-01-01, in ms.
    const EPOCH_GAP_MS: i64 = 11_644_473_600_000;

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return (0, false);
    }
    let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
    let times =
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    let mut name = [0u16; 1024];
    let mut len = name.len() as u32;
    let named = unsafe { QueryFullProcessImageNameW(handle, 0, name.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    let started_ms = if times != 0 && creation != 0 {
        (creation / 10_000) as i64 - EPOCH_GAP_MS
    } else {
        0
    };
    let claude_code = named != 0
        && String::from_utf16_lossy(&name[..len as usize])
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|file| file.eq_ignore_ascii_case("claude.exe"));
    (started_ms, claude_code)
}

// ── A process in WSL ────────────────────────────────────────────────────────

/// Which process in WSL holds the client end of a loopback connection, asked
/// of a shell kept running there.
#[cfg(target_os = "windows")]
mod wsl {
    use std::net::SocketAddr;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use once_cell::sync::Lazy;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
    use tokio::process::{Child, ChildStdin, ChildStdout};

    use super::{now_ms, ProcessKey};

    /// Runs in WSL as the distro's default user. It first prints `boot
    /// <uptime in seconds> <clock ticks per second>`, then answers each line
    /// `<client port> <server port>` with `<pid> <start, in ticks since boot>
    /// <1 for Claude Code, else 0>` for the process holding the socket whose
    /// own port is the client port and whose far end is 127.0.0.1 at the
    /// server port, or `-` when no process of that user holds it. Claude Code
    /// is a process named `claude` (its native install's launcher) or one
    /// running a program of that install (`~/.local/share/claude/versions/`).
    const SCRIPT: &str = r#"hz=$(getconf CLK_TCK)
read -r up _ < /proc/uptime
echo boot $up $hz
while read -r c s; do
  lp=$(printf %04X "$c"); rp=$(printf %04X "$s")
  ino=$(awk -v l=":$lp" -v r="0100007F:$rp" 'substr($2, length($2) - 4) == l && substr($3, length($3) - 12) == r && $10 != 0 { print $10; exit }' /proc/net/tcp /proc/net/tcp6 2>/dev/null)
  pid=
  if [ -n "$ino" ]; then
    f=$(find /proc/[0-9]*/fd -maxdepth 1 -lname "socket:\[$ino\]" -print -quit 2>/dev/null)
    pid=${f#/proc/}; pid=${pid%%/*}
  fi
  st=
  [ -n "$pid" ] && st=$(cat /proc/$pid/stat 2>/dev/null)
  if [ -z "$st" ]; then echo -; continue; fi
  set -- ${st##*)}
  comm=$(cat /proc/$pid/comm 2>/dev/null); exe=$(readlink /proc/$pid/exe 2>/dev/null)
  claude=0
  case $comm in claude) claude=1;; esac
  case $exe in */claude/versions/*) claude=1;; esac
  echo $pid ${20} $claude
done
"#;

    /// How long the shell may take to start, and to answer.
    const START_WITHIN: Duration = Duration::from_secs(10);
    const ANSWER_WITHIN: Duration = Duration::from_secs(2);
    /// After the shell fails, it is not started again for this long.
    const RETRY_AFTER: Duration = Duration::from_secs(30);

    struct Shell {
        distro: Option<String>,
        _child: Child,
        input: ChildStdin,
        output: Lines<BufReader<ChildStdout>>,
        /// When WSL booted, on this machine's clock (Unix ms).
        boot_ms: i64,
        ticks_per_sec: i64,
    }

    #[derive(Default)]
    struct State {
        shell: Option<Shell>,
        failed_at: Option<Instant>,
    }

    static STATE: Lazy<tokio::sync::Mutex<State>> = Lazy::new(Default::default);

    /// The distro of Switchy's Claude mirror directory, whose Claude Code it
    /// routes; WSL's default distro when none is set.
    fn distro() -> Option<String> {
        crate::settings::get_claude_mirror_override_dir()
            .and_then(|dir| crate::proxy::codex_engine::wsl_distro(&dir))
    }

    /// The process in WSL holding the client end of a loopback connection
    /// to `server`, if it is in WSL and the shell can be asked.
    pub(super) async fn owner_of(client: SocketAddr, server: SocketAddr) -> Option<ProcessKey> {
        let distro = distro();
        let mut state = STATE.lock().await;
        if state
            .shell
            .as_ref()
            .is_some_and(|shell| shell.distro != distro)
        {
            state.shell = None;
        }
        if state.shell.is_none() {
            if state.failed_at.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
                return None;
            }
            match tokio::time::timeout(START_WITHIN, start(distro)).await {
                Ok(Ok(shell)) => state.shell = Some(shell),
                failed => {
                    let why = failed.map_or_else(
                        |_| "it did not start in time".into(),
                        |r| r.err().unwrap_or_default(),
                    );
                    log::warn!("[login_holder] cannot look up processes in WSL: {why}");
                    state.failed_at = Some(Instant::now());
                    return None;
                }
            }
        }
        let shell = state.shell.as_mut()?;
        match tokio::time::timeout(ANSWER_WITHIN, ask(shell, client.port(), server.port())).await {
            Ok(Ok(found)) => found,
            failed => {
                let why = failed.map_or_else(
                    |_| "no answer in time".into(),
                    |r| r.err().unwrap_or_default(),
                );
                log::warn!("[login_holder] the WSL process lookup failed: {why}");
                state.shell = None;
                state.failed_at = Some(Instant::now());
                None
            }
        }
    }

    async fn start(distro: Option<String>) -> Result<Shell, String> {
        let mut command = tokio::process::Command::new("wsl.exe");
        if let Some(distro) = &distro {
            command.args(["-d", distro]);
        }
        // `-e` runs sh itself, so no login shell reads the script first.
        command
            .args(["-e", "sh", "-c", SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|e| format!("wsl.exe: {e}"))?;
        let input = child.stdin.take().ok_or("wsl.exe has no input")?;
        let mut output =
            BufReader::new(child.stdout.take().ok_or("wsl.exe has no output")?).lines();
        let first = output
            .next_line()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the WSL shell ended at once")?;
        let mut words = first.split_whitespace();
        let (Some("boot"), Some(up), Some(hz)) = (words.next(), words.next(), words.next()) else {
            return Err(format!("the WSL shell began with {first:?}"));
        };
        let up: f64 = up
            .parse()
            .map_err(|_| format!("the WSL shell began with {first:?}"))?;
        let ticks_per_sec: i64 = hz
            .parse()
            .ok()
            .filter(|hz| *hz > 0)
            .ok_or_else(|| format!("the WSL shell began with {first:?}"))?;
        Ok(Shell {
            distro,
            _child: child,
            input,
            output,
            boot_ms: now_ms() - (up * 1000.0) as i64,
            ticks_per_sec,
        })
    }

    async fn ask(
        shell: &mut Shell,
        client: u16,
        server: u16,
    ) -> Result<Option<ProcessKey>, String> {
        shell
            .input
            .write_all(format!("{client} {server}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        shell.input.flush().await.map_err(|e| e.to_string())?;
        let line = shell
            .output
            .next_line()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the WSL shell ended")?;
        Ok(parse(&line, shell.boot_ms, shell.ticks_per_sec))
    }

    /// `<pid> <start ticks> <0|1>` is that process; `-` is none.
    fn parse(line: &str, boot_ms: i64, ticks_per_sec: i64) -> Option<ProcessKey> {
        let mut words = line.split_whitespace();
        let pid = words.next()?.parse().ok()?;
        let ticks: i64 = words.next()?.parse().ok()?;
        let claude_code = words.next()? == "1";
        Some(ProcessKey {
            pid,
            started_ms: boot_ms + ticks * 1000 / ticks_per_sec,
            claude_code,
            in_wsl: true,
        })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn reads_the_shells_answer() {
            let found = super::parse("368066 149961976 1", 1_000, 100).expect("a process");
            assert_eq!(found.pid, 368066);
            assert_eq!(found.started_ms, 1_000 + 1_499_619_760);
            assert!(found.claude_code && found.in_wsl);
            assert!(
                !super::parse("368068 149961983 0", 0, 100)
                    .unwrap()
                    .claude_code
            );
            assert_eq!(super::parse("-", 0, 100), None);
            assert_eq!(super::parse("", 0, 100), None);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod wsl {
    pub(super) async fn owner_of(
        _client: std::net::SocketAddr,
        _server: std::net::SocketAddr,
    ) -> Option<super::ProcessKey> {
        None
    }
}

// ── Which card a login is ───────────────────────────────────────────────────

fn card_login_of(root: &Value) -> Option<(String, i64)> {
    let oauth = root.get("claudeAiOauth")?;
    let token = oauth
        .get("accessToken")?
        .as_str()
        .filter(|s| !s.is_empty())?;
    let expires_at = oauth.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    Some((token.to_string(), expires_at))
}

/// Learns the login each Official Claude card holds now, and the one in the
/// live store under the card recorded as its owner. Logins learnt earlier are
/// kept until they expire, since a running Claude Code can still hold one a
/// renewal has replaced.
fn learn_card_logins(db: &Database) {
    let mut found = Vec::new();
    if let Ok(cards) = db.get_all_providers("claude") {
        for card in cards.values() {
            if !super::claude_pool::is_oauth_provider(card) {
                continue;
            }
            if let Ok(root) = store::read_snapshot(&paths::snapshot_credentials_path(&card.id)) {
                if let Some((token, expires_at)) = card_login_of(&root) {
                    found.push((token, card.id.clone(), expires_at));
                }
            }
        }
    }
    if let (Some(owner), Ok(Some(bytes))) = (
        claude_account::read_live_owner(),
        claude_account::read_live_credentials(),
    ) {
        if let Some((token, expires_at)) = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .as_ref()
            .and_then(card_login_of)
        {
            found.push((token, owner.provider_id, expires_at));
        }
    }
    let now = now_ms();
    let mut logins = LOGINS.lock().unwrap_or_else(|e| e.into_inner());
    logins.retain(|_, login| login.expires_at > now);
    for (token, card, expires_at) in found {
        logins.insert(fingerprint(&token), CardLogin { card, expires_at });
    }
}

/// The card whose login `token` is, looking at the cards' stored logins again
/// when it is not one already known.
fn card_of_login(db: &Database, token: &str) -> Option<CardLogin> {
    let key = fingerprint(token);
    if let Some(hit) = LOGINS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(hit.clone());
    }
    {
        let mut last = LAST_SCAN.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|at| at.elapsed() < SCAN_GAP) {
            return None;
        }
        *last = Some(Instant::now());
    }
    learn_card_logins(db);
    LOGINS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
}

/// The current Claude card's id and its login's expiry, when it is a sign-in
/// card.
fn current_card_login(db: &Database) -> Option<CardLogin> {
    let id =
        crate::settings::get_effective_current_provider(db, &crate::app_config::AppType::Claude)
            .ok()??;
    let card = db.get_provider_by_id(&id, "claude").ok()??;
    if !super::claude_pool::is_oauth_provider(&card) {
        return None;
    }
    let expires_at = store::read_snapshot(&paths::snapshot_credentials_path(&id))
        .ok()
        .as_ref()
        .and_then(card_login_of)
        .map_or(i64::MAX, |(_, expires_at)| expires_at);
    Some(CardLogin {
        card: id,
        expires_at,
    })
}

// ── What each process holds ─────────────────────────────────────────────────

/// The Claude sign-in login a request carries, if any.
pub(crate) fn sign_in_login(headers: &http::HeaderMap) -> Option<String> {
    ["authorization", "x-api-key"]
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok())
        .map(|value| {
            let value = value.trim();
            value
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map_or(value, |(_, token)| token.trim())
        })
        .find(|token| token.starts_with("sk-ant-oat"))
        .map(str::to_string)
}

/// Notes the login a request from `client` carries, when it comes from a
/// Claude Code process.
pub(crate) async fn note_request(db: &Database, client: &Client, headers: &http::HeaderMap) {
    let Some(token) = sign_in_login(headers) else {
        return;
    };
    if let Some(process) = client.process().await.filter(|process| process.claude_code) {
        note_login(db, process, &token);
    }
}

fn note_login(db: &Database, process: ProcessKey, token: &str) {
    let login = card_of_login(db, token);
    let mut holders = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    holders.retain(|_, holder| holder.seen.elapsed() < FORGET_AFTER);
    let before = holders
        .get(&process)
        .and_then(|holder| holder.login.as_ref())
        .map(|login| login.card.clone());
    let after = login.as_ref().map(|login| login.card.clone());
    holders.insert(
        process,
        Holder {
            login,
            seen: Instant::now(),
        },
    );
    drop(holders);
    if before != after {
        CHANGED.send_modify(|generation| *generation += 1);
    }
}

/// The card whose login `process` holds, until that login expires; `None`
/// when it is unknown or the process is not Claude Code.
pub(crate) fn held_card(db: &Database, process: ProcessKey) -> Option<String> {
    if !process.claude_code {
        return None;
    }
    let now = now_ms();
    let mut holders = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(holder) = holders.get_mut(&process) {
        holder.seen = Instant::now();
        return holder
            .login
            .as_ref()
            .filter(|login| now < login.expires_at)
            .map(|login| login.card.clone());
    }
    drop(holders);
    let just_started =
        process.started_ms > 0 && (0..=FIRST_SIGHT_MS).contains(&(now - process.started_ms));
    let login = if just_started {
        current_card_login(db)
    } else {
        None
    };
    let card = login.as_ref().map(|login| login.card.clone());
    HOLDERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(process)
        .or_insert(Holder {
            login,
            seen: Instant::now(),
        });
    card
}

#[cfg(test)]
pub(crate) fn forget_all() {
    HOLDERS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    LOGINS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *LAST_SCAN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
pub(crate) fn note_login_for_test(db: &Database, process: ProcessKey, token: &str) {
    note_login(db, process, token);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{CapturedClaudeAccountMeta, Provider, ProviderMeta};
    use serde_json::json;

    struct Home {
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().expect("temp home");
            let previous = std::env::var_os(crate::paths::ENV_TEST_HOME);
            std::env::set_var(crate::paths::ENV_TEST_HOME, dir.path());
            crate::settings::reload_settings().expect("reload settings");
            forget_all();
            Self {
                _dir: dir,
                previous,
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(crate::paths::ENV_TEST_HOME, value),
                None => std::env::remove_var(crate::paths::ENV_TEST_HOME),
            }
            let _ = crate::settings::reload_settings();
            forget_all();
        }
    }

    fn card(db: &Database, id: &str, token: &str, expires_at: i64) {
        let mut p = Provider::with_id(id.into(), id.into(), json!({ "env": {} }), None);
        p.category = Some("official".into());
        p.meta = Some(ProviderMeta {
            captured_claude_account: Some(CapturedClaudeAccountMeta {
                account_uuid: format!("uuid-{id}"),
                email_address: format!("{id}@example.invalid"),
                captured_at: 1,
            }),
            ..Default::default()
        });
        db.save_provider("claude", &p).expect("save card");
        let path = paths::snapshot_credentials_path(id);
        std::fs::create_dir_all(path.parent().unwrap()).expect("snapshot dir");
        let login = json!({ "claudeAiOauth": {
            "accessToken": token, "refreshToken": format!("r-{token}"), "expiresAt": expires_at } });
        std::fs::write(path, login.to_string()).expect("store login");
    }

    fn process(pid: u32, started_ms: i64) -> ProcessKey {
        ProcessKey {
            pid,
            started_ms,
            claude_code: true,
            in_wsl: false,
        }
    }

    fn headers(value: &str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert("authorization", value.parse().unwrap());
        h
    }

    #[test]
    fn reads_a_claude_sign_in_login_and_nothing_else() {
        assert_eq!(
            sign_in_login(&headers("Bearer sk-ant-oat01-abc")).as_deref(),
            Some("sk-ant-oat01-abc")
        );
        assert_eq!(sign_in_login(&headers("Bearer sk-ant-api03-key")), None);
        assert_eq!(sign_in_login(&headers("Bearer PROXY_MANAGED")), None);
        let mut h = http::HeaderMap::new();
        h.insert("x-api-key", "sk-ant-oat01-xyz".parse().unwrap());
        assert_eq!(sign_in_login(&h).as_deref(), Some("sk-ant-oat01-xyz"));
        assert_eq!(sign_in_login(&http::HeaderMap::new()), None);
    }

    #[test]
    #[serial_test::serial]
    fn a_process_holds_the_card_whose_login_its_last_request_carried() {
        let _home = Home::new();
        let db = Database::memory().expect("db");
        let later = now_ms() + 8 * 60 * 60 * 1000;
        card(&db, "card-x", "sk-ant-oat01-x", later);
        card(&db, "card-y", "sk-ant-oat01-y", later);
        db.set_current_provider("claude", "card-y")
            .expect("current");
        let session = process(4242, 1);

        // Its last request carried X's login: it holds X's, whatever is current.
        note_login(&db, session, "sk-ant-oat01-x");
        assert_eq!(held_card(&db, session).as_deref(), Some("card-x"));
        // Its next request carries Y's: from then on it holds Y's.
        let changes = watch_changes();
        note_login(&db, session, "sk-ant-oat01-y");
        assert_eq!(held_card(&db, session).as_deref(), Some("card-y"));
        assert!(changes.has_changed().unwrap());
        // Another process is not affected.
        note_login(&db, process(4343, 1), "sk-ant-oat01-x");
        assert_eq!(held_card(&db, session).as_deref(), Some("card-y"));
        // A program that is not Claude Code, such as a relay for other
        // sessions, holds none.
        let relay = ProcessKey {
            claude_code: false,
            ..process(4444, 1)
        };
        note_login(&db, relay, "sk-ant-oat01-x");
        assert_eq!(held_card(&db, relay), None);
        // The same id with another start is another process.
        assert_eq!(held_card(&db, process(4242, 2)), None);
    }

    #[test]
    #[serial_test::serial]
    fn a_login_renewed_since_still_names_its_card() {
        let _home = Home::new();
        let db = Database::memory().expect("db");
        let later = now_ms() + 8 * 60 * 60 * 1000;
        card(&db, "card-x", "sk-ant-oat01-x1", later);
        let session = process(5000, 1);
        note_login(&db, session, "sk-ant-oat01-x1");
        // The card's login is renewed; the process still holds the old token.
        card(&db, "card-x", "sk-ant-oat01-x2", later + 1);
        *LAST_SCAN.lock().unwrap() = None;
        note_login(&db, process(5001, 1), "sk-ant-oat01-x2");
        note_login(&db, session, "sk-ant-oat01-x1");
        assert_eq!(held_card(&db, session).as_deref(), Some("card-x"));
    }

    #[test]
    #[serial_test::serial]
    fn an_unknown_or_expired_login_takes_the_current_route() {
        let _home = Home::new();
        let db = Database::memory().expect("db");
        let now = now_ms();
        card(&db, "card-x", "sk-ant-oat01-x", now + 60_000);
        card(&db, "card-w", "sk-ant-oat01-w", now - 1_000);
        card(&db, "card-y", "sk-ant-oat01-y", now + 8 * 60 * 60 * 1000);
        db.set_current_provider("claude", "card-y")
            .expect("current");

        let unknown = process(6000, 1);
        note_login(&db, unknown, "sk-ant-oat01-nobody");
        assert_eq!(held_card(&db, unknown), None);

        // A login a minute from its expiry is still sent as it is.
        let expiring = process(6001, 1);
        note_login(&db, expiring, "sk-ant-oat01-x");
        assert_eq!(held_card(&db, expiring).as_deref(), Some("card-x"));

        // An expired one is refused, and Claude Code goes back to the file,
        // which holds the current card's.
        let expired = process(6002, 1);
        note_login(&db, expired, "sk-ant-oat01-w");
        assert_eq!(held_card(&db, expired), None);
    }

    #[test]
    #[serial_test::serial]
    fn a_process_first_seen_as_it_starts_holds_the_current_card() {
        let _home = Home::new();
        let db = Database::memory().expect("db");
        let later = now_ms() + 8 * 60 * 60 * 1000;
        card(&db, "card-x", "sk-ant-oat01-x", later);
        card(&db, "card-y", "sk-ant-oat01-y", later);
        db.set_current_provider("claude", "card-x")
            .expect("current");

        let fresh = process(7000, now_ms() - 2_000);
        let old = process(7001, now_ms() - 10 * 60 * 1000);
        let unknown_start = process(7002, 0);
        let other_program = ProcessKey {
            claude_code: false,
            ..process(7003, now_ms() - 2_000)
        };
        assert_eq!(held_card(&db, fresh).as_deref(), Some("card-x"));
        assert_eq!(held_card(&db, old), None);
        assert_eq!(held_card(&db, unknown_start), None);
        assert_eq!(held_card(&db, other_program), None);

        // A switch: the fresh process keeps X's login, the others follow.
        db.set_current_provider("claude", "card-y").expect("switch");
        assert_eq!(held_card(&db, fresh).as_deref(), Some("card-x"));
        assert_eq!(held_card(&db, old), None);
    }

    /// The proxy server on a port of its own, with two sign-in cards X and Y
    /// (Y current) whose own proxies are local stubs recording each CONNECT's
    /// request line.
    #[cfg(target_os = "windows")]
    struct Served {
        _home: Home,
        db: std::sync::Arc<Database>,
        server: crate::proxy::server::ProxyServer,
        port: u16,
        seen: HashMap<&'static str, std::sync::Arc<Mutex<Vec<String>>>>,
    }

    #[cfg(target_os = "windows")]
    const CONNECT_LINE: &str = "CONNECT api.anthropic.com:443 HTTP/1.1";

    #[cfg(target_os = "windows")]
    impl Served {
        async fn start() -> Self {
            use crate::provider::ProviderProxyConfig;
            use std::sync::Arc;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let home = Home::new();
            let db = Arc::new(Database::memory().expect("db"));
            // No exit observation, whose own CONNECT would reach the stubs.
            let mut pool = db.get_account_pool_config().unwrap();
            pool.blocked_exit_countries.clear();
            db.set_account_pool_config(&pool).unwrap();
            let later = now_ms() + 8 * 60 * 60 * 1000;

            let mut seen = HashMap::new();
            for id in ["card-x", "card-y"] {
                let proxy = TcpListener::bind("127.0.0.1:0").await.expect("card proxy");
                let port = proxy.local_addr().unwrap().port();
                let lines = Arc::new(Mutex::new(Vec::<String>::new()));
                let record = lines.clone();
                tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = proxy.accept().await else {
                            return;
                        };
                        let record = record.clone();
                        tokio::spawn(async move {
                            let mut head = Vec::new();
                            let mut byte = [0u8; 1];
                            while !head.ends_with(b"\r\n\r\n") {
                                if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                head.push(byte[0]);
                            }
                            let line = String::from_utf8_lossy(&head);
                            record
                                .lock()
                                .unwrap()
                                .push(line.lines().next().unwrap_or_default().to_string());
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            let mut rest = [0u8; 64];
                            while stream.read(&mut rest).await.unwrap_or(0) > 0 {}
                        });
                    }
                });
                seen.insert(id, lines);
                card(&db, id, &format!("sk-ant-oat01-{id}"), later);
                let mut provider = db.get_provider_by_id(id, "claude").unwrap().expect("card");
                provider.meta.as_mut().unwrap().proxy_config = Some(ProviderProxyConfig {
                    enabled: true,
                    proxy_type: Some("http".into()),
                    proxy_host: Some("127.0.0.1".into()),
                    proxy_port: Some(port),
                    proxy_username: None,
                    proxy_password: None,
                });
                db.save_provider("claude", &provider).expect("save card");
            }
            db.set_current_provider("claude", "card-y")
                .expect("current");

            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let server = crate::proxy::server::ProxyServer::new(
                crate::proxy::types::ProxyConfig {
                    listen_port: port,
                    ..Default::default()
                },
                db.clone(),
                None,
            );
            server.start().await.expect("start the proxy");
            Self {
                _home: home,
                db,
                server,
                port,
                seen,
            }
        }

        fn seen(&self, id: &str) -> Vec<String> {
            self.seen[id].lock().unwrap().clone()
        }
    }

    #[cfg(target_os = "windows")]
    async fn head_of(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                break;
            }
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    #[cfg(target_os = "windows")]
    fn request_with(token: &str) -> String {
        format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        )
    }

    /// Through the proxy server itself: a request carrying X's login, then a
    /// tunnel from the same Claude Code process, which leaves through X's
    /// proxy while Y is current; then Y's login, which closes that tunnel and
    /// sends the next through Y's proxy. The same from a program that is not
    /// Claude Code goes through Y's proxy throughout.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[serial_test::serial]
    async fn the_server_sends_a_tunnel_through_the_proxy_of_the_login_its_process_sent() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let served = Served::start().await;
        let port = served.port;
        let send = |token: &'static str| async move {
            let mut request = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            request
                .write_all(request_with(token).as_bytes())
                .await
                .unwrap();
            assert!(head_of(&mut request).await.starts_with("HTTP/1.1 200"));
        };
        let open_tunnel = || async move {
            let mut tunnel = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            tunnel
                .write_all(
                    format!("{CONNECT_LINE}\r\nHost: api.anthropic.com:443\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            assert!(head_of(&mut tunnel).await.starts_with("HTTP/1.1 200"));
            tunnel
        };

        // This test binary is not Claude Code: its login is not held.
        send("sk-ant-oat01-card-x").await;
        let _tunnel = open_tunnel().await;
        assert_eq!(served.seen("card-y"), vec![CONNECT_LINE.to_string()]);
        assert!(served.seen("card-x").is_empty());

        // Taken for Claude Code, it is.
        TAKEN_FOR_CLAUDE_CODE.store(std::process::id(), Ordering::SeqCst);
        send("sk-ant-oat01-card-x").await;
        let mut tunnel = open_tunnel().await;
        assert_eq!(served.seen("card-x"), vec![CONNECT_LINE.to_string()]);
        assert_eq!(served.seen("card-y").len(), 1);

        send("sk-ant-oat01-card-y").await;
        // The tunnel opened for X closes well before its three-second check.
        let mut rest = [0u8; 16];
        let closed = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            tunnel.read(&mut rest),
        )
        .await;
        assert!(matches!(closed, Ok(Ok(0)) | Ok(Err(_))), "{closed:?}");

        let _tunnel = open_tunnel().await;
        assert_eq!(served.seen("card-y").len(), 2);
        assert_eq!(served.seen("card-x").len(), 1);

        TAKEN_FOR_CLAUDE_CODE.store(0, Ordering::SeqCst);
        let _ = served.server.stop().await;
    }

    /// A Python process in WSL, driven a line at a time: `send <token>` sends
    /// a request carrying that login and prints the reply's status line;
    /// `tunnel <host>` opens a tunnel to `<host>:443`, keeps it open and prints
    /// the reply's status line and its own port; `closed <n>` says whether
    /// the proxy has closed its n-th tunnel. Named `claude` when it plays a
    /// Claude Code session.
    #[cfg(target_os = "windows")]
    const IN_WSL: &str = r"import ctypes, socket, sys
if sys.argv[1] == 'claude':
    ctypes.CDLL(None).prctl(15, b'claude', 0, 0, 0)
port = int(sys.argv[2])
tunnels = []
def head(s):
    h = b''
    while not h.endswith(b'\r\n\r\n'):
        c = s.recv(1)
        if not c:
            break
        h += c
    return h.split(b'\r\n')[0].decode()
while True:
    line = sys.stdin.readline()
    if not line:
        break
    cmd, _, arg = line.strip().partition(' ')
    if cmd == 'send':
        s = socket.create_connection(('127.0.0.1', port), timeout=20)
        s.sendall(('GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ' + arg + '\r\nConnection: close\r\n\r\n').encode())
        print(head(s), flush=True)
        s.close()
    elif cmd == 'tunnel':
        s = socket.create_connection(('127.0.0.1', port), timeout=20)
        s.sendall(('CONNECT ' + arg + ':443 HTTP/1.1\r\nHost: ' + arg + ':443\r\n\r\n').encode())
        print(head(s), s.getsockname()[1], flush=True)
        tunnels.append(s)
    elif cmd == 'closed':
        s = tunnels[int(arg)]
        s.settimeout(1.5)
        try:
            print('closed' if s.recv(16) == b'' else 'data', flush=True)
        except socket.timeout:
            print('open', flush=True)
        except OSError:
            print('closed', flush=True)
";

    #[cfg(target_os = "windows")]
    struct InWsl {
        _child: tokio::process::Child,
        input: tokio::process::ChildStdin,
        output: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    }

    #[cfg(target_os = "windows")]
    impl InWsl {
        fn start(name: &str, port: u16) -> Self {
            use tokio::io::AsyncBufReadExt;
            let mut child = tokio::process::Command::new("wsl.exe")
                .args(["-e", "python3", "-c", IN_WSL, name, &port.to_string()])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("run python3 in WSL");
            let input = child.stdin.take().unwrap();
            let output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
            Self {
                _child: child,
                input,
                output,
            }
        }

        async fn ask(&mut self, line: &str) -> String {
            use tokio::io::AsyncWriteExt;
            self.input
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            self.input.flush().await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(30), self.output.next_line())
                .await
                .expect("an answer from WSL")
                .unwrap()
                .unwrap_or_default()
        }
    }

    /// WSL sessions reach the proxy at 127.0.0.1 under mirrored networking,
    /// where Windows has no row for their end of the connection; the proxy
    /// finds the process in WSL. Two Claude Code sessions in WSL and another
    /// WSL program, across a switch from X to Y: each session's tunnels
    /// leave through the proxy of the card whose login it last sent, the
    /// other program's through the current card's, and nothing is refused.
    /// Skipped where WSL cannot run `python3`.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[serial_test::serial]
    async fn wsl_sessions_tunnel_through_the_proxy_of_the_login_each_sent() {
        let probe = tokio::process::Command::new("wsl.exe")
            .args(["-e", "python3", "-c", "print('ok')"])
            .output()
            .await;
        if !probe.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "ok") {
            eprintln!("WSL with python3 is not available here; skipped");
            return;
        }
        let served = Served::start().await;
        let port = served.port;
        let connect = |host: &str| format!("CONNECT {host}:443 HTTP/1.1");
        served
            .db
            .set_current_provider("claude", "card-x")
            .expect("X current");
        let mut one = InWsl::start("claude", port);
        let mut two = InWsl::start("claude", port);
        let mut other = InWsl::start("python3", port);

        // Session one runs on X.
        assert!(one
            .ask("send sk-ant-oat01-card-x")
            .await
            .starts_with("HTTP/1.1 200"));
        let reply = one.ask("tunnel api.anthropic.com").await;
        let (status, wsl_port) = reply.rsplit_once(' ').expect("status and port");
        assert!(status.starts_with("HTTP/1.1 200"), "{reply}");
        assert_eq!(served.seen("card-x"), vec![connect("api.anthropic.com")]);
        // Windows has no row for the WSL end of the tunnel's connection; the
        // proxy finds its process in WSL, and takes it for Claude Code.
        let proxy_end: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let wsl_end: SocketAddr = format!("127.0.0.1:{wsl_port}").parse().unwrap();
        assert_eq!(windows_owner(wsl_end, proxy_end), None);
        let found = Client::new(wsl_end, Some(proxy_end))
            .process()
            .await
            .expect("the process in WSL");
        assert!(found.in_wsl && found.claude_code, "{found:?}");
        assert!(
            (0..=FIRST_SIGHT_MS).contains(&(now_ms() - found.started_ms)),
            "started {} ms ago",
            now_ms() - found.started_ms
        );

        // The switch: Y is current. Session two starts on Y's login.
        served
            .db
            .set_current_provider("claude", "card-y")
            .expect("switch");
        assert!(two
            .ask("send sk-ant-oat01-card-y")
            .await
            .starts_with("HTTP/1.1 200"));
        assert!(two
            .ask("tunnel platform.claude.com")
            .await
            .starts_with("HTTP/1.1 200"));
        // Session one has sent nothing since: it still holds X's login, and
        // its next call leaves through X's proxy.
        assert!(one
            .ask("tunnel api.anthropic.com")
            .await
            .starts_with("HTTP/1.1 200"));
        // A WSL program that is not Claude Code is held to no login.
        assert!(other
            .ask("send sk-ant-oat01-card-x")
            .await
            .starts_with("HTTP/1.1 200"));
        assert!(other
            .ask("tunnel mcp-proxy.anthropic.com")
            .await
            .starts_with("HTTP/1.1 200"));
        assert_eq!(
            served.seen("card-x"),
            vec![connect("api.anthropic.com"), connect("api.anthropic.com")]
        );
        assert_eq!(
            served.seen("card-y"),
            vec![
                connect("platform.claude.com"),
                connect("mcp-proxy.anthropic.com")
            ]
        );

        // Session one's next request carries Y's login: its tunnels through
        // X's proxy close, session two's stays open, and session one's next
        // tunnel leaves through Y's proxy.
        assert!(one
            .ask("send sk-ant-oat01-card-y")
            .await
            .starts_with("HTTP/1.1 200"));
        assert_eq!(one.ask("closed 0").await, "closed");
        assert_eq!(one.ask("closed 1").await, "closed");
        assert_eq!(two.ask("closed 0").await, "open");
        assert!(one
            .ask("tunnel api.anthropic.com")
            .await
            .starts_with("HTTP/1.1 200"));
        assert_eq!(served.seen("card-x").len(), 2);
        assert_eq!(
            served.seen("card-y"),
            vec![
                connect("platform.claude.com"),
                connect("mcp-proxy.anthropic.com"),
                connect("api.anthropic.com")
            ]
        );

        let _ = served.server.stop().await;
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn finds_the_process_on_the_other_end_of_a_loopback_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
        let server = listener.local_addr().unwrap();
        let _stream = std::net::TcpStream::connect(server).expect("connect");
        let (_accepted, peer) = listener.accept().expect("accept");
        let owner = windows_owner(peer, server).flatten().expect("owner");
        assert_eq!(owner.pid, std::process::id());
        let started = owner.started_ms;
        assert!(started > 0 && started <= now_ms(), "start {started}");
        // The test binary is not Claude Code.
        assert!(!owner.claude_code && !owner.in_wsl);
        assert_eq!(Client::new(peer, Some(server)).process().await, Some(owner));
        assert!(Client::new("10.0.0.1:5555".parse().unwrap(), Some(server))
            .process()
            .await
            .is_none());
    }

    #[cfg(target_os = "windows")]
    static PROBE_LOG: std::sync::OnceLock<Mutex<std::fs::File>> = std::sync::OnceLock::new();

    /// The probe instance's log: every record at info and above, to a file.
    #[cfg(target_os = "windows")]
    struct ProbeLog;

    #[cfg(target_os = "windows")]
    impl log::Log for ProbeLog {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Info
        }

        fn log(&self, record: &log::Record) {
            use std::io::Write;
            if let Some(file) = PROBE_LOG.get() {
                let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(
                    file,
                    "{} {} {}",
                    chrono::Utc::now().format("%H:%M:%S%.3f"),
                    record.level(),
                    record.args()
                );
            }
        }

        fn flush(&self) {}
    }

    /// A test instance of the proxy, for a probe run from outside it (such as
    /// `_runs/2026_12_14_sw420/wsl_probe.py`); `cargo test` leaves it out.
    /// `SWITCHY_PROBE_INSTANCE` names a JSON file: `port`; `model_base_url`,
    /// where the cards' model requests go, through each card's proxy;
    /// `cards`, each with `id`, `proxy_port` (its own HTTP proxy on
    /// 127.0.0.1), `access_token` and `expires_at`; `current`; `control`, a
    /// file whose lines each name the card to make current, or say `stop`;
    /// `ready`, a file written once the proxy listens; and `log`, the file
    /// the proxy's log goes to. It runs with a test home and an in-memory
    /// database.
    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore]
    async fn probe_instance() {
        use crate::provider::ProviderProxyConfig;

        let Some(path) = std::env::var_os("SWITCHY_PROBE_INSTANCE") else {
            eprintln!("SWITCHY_PROBE_INSTANCE is not set");
            return;
        };
        let spec: Value =
            serde_json::from_slice(&std::fs::read(path).expect("read the instance file"))
                .expect("the instance file is JSON");
        let text = |key: &str| spec[key].as_str().expect(key).to_string();
        let file = std::fs::File::create(text("log")).expect("create the log");
        let _ = PROBE_LOG.set(Mutex::new(file));
        let _ = log::set_logger(&ProbeLog);
        log::set_max_level(log::LevelFilter::Info);

        let _home = Home::new();
        let db = std::sync::Arc::new(Database::memory().expect("db"));
        // No exit observation, whose own CONNECT would reach the card proxies.
        let mut pool = db.get_account_pool_config().unwrap();
        pool.blocked_exit_countries.clear();
        db.set_account_pool_config(&pool).unwrap();
        *crate::proxy::claude_pool::TEST_API_BASE_URL.lock().unwrap() =
            Some(text("model_base_url"));
        for entry in spec["cards"].as_array().expect("cards") {
            let id = entry["id"].as_str().expect("card id");
            card(
                &db,
                id,
                entry["access_token"].as_str().expect("access_token"),
                entry["expires_at"].as_i64().expect("expires_at"),
            );
            let mut provider = db.get_provider_by_id(id, "claude").unwrap().expect("card");
            provider.meta.as_mut().unwrap().proxy_config = Some(ProviderProxyConfig {
                enabled: true,
                proxy_type: Some("http".into()),
                proxy_host: Some("127.0.0.1".into()),
                proxy_port: Some(entry["proxy_port"].as_u64().expect("proxy_port") as u16),
                proxy_username: None,
                proxy_password: None,
            });
            db.save_provider("claude", &provider).expect("save card");
        }
        db.set_current_provider("claude", &text("current"))
            .expect("current");
        let server = crate::proxy::server::ProxyServer::new(
            crate::proxy::types::ProxyConfig {
                listen_port: spec["port"].as_u64().expect("port") as u16,
                ..Default::default()
            },
            db.clone(),
            None,
        );
        server.start().await.expect("start the proxy");
        log::info!("[probe] listening; {} is current", text("current"));
        std::fs::write(text("ready"), "ready").expect("write ready");

        let control = text("control");
        let mut done = 0;
        'run: loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let lines: Vec<String> = std::fs::read_to_string(&control)
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().to_string())
                .collect();
            for line in lines.iter().skip(done) {
                if line == "stop" {
                    break 'run;
                }
                if !line.is_empty() {
                    db.set_current_provider("claude", line).expect("switch");
                    log::info!("[probe] switched: {line} is current");
                }
            }
            done = lines.len();
        }
        let _ = server.stop().await;
    }
}
