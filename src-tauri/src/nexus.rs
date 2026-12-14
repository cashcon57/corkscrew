use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

const NEXUS_API_BASE: &str = "https://api.nexusmods.com/v1";

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum NexusError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Invalid NXM link: {0}")]
    InvalidNxmLink(String),

    #[error("URL parse error: {0}")]
    UrlParse(#[from] url::ParseError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("API error ({status}): {message}")]
    Api { status: u16, message: String },

    #[error("Missing download links in API response")]
    NoDownloadLinks,

    #[error("Rate limited by NexusMods API (retry after {retry_after}s; hourly remaining: {hourly_remaining}, daily remaining: {daily_remaining})")]
    RateLimited {
        retry_after: u64,
        hourly_remaining: i64,
        daily_remaining: i64,
    },

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("Response parse error: {0}")]
    ParseError(String),
}

pub type Result<T> = std::result::Result<T, NexusError>;

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// Metadata for a single file available on a Nexus Mods page.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NexusModFile {
    pub mod_id: i64,
    pub file_id: i64,
    pub name: String,
    pub version: String,
    pub file_name: String,
    pub size_kb: i64,
    pub description: String,
    pub category: String,
}

/// Parse raw JSON file entries from the NexusMods API into typed structs.
///
/// The `default_mod_id` is used when individual file entries don't include
/// a `mod_id` field (the v1 /files.json endpoint omits it since the mod_id
/// is already in the URL).
pub fn parse_mod_files(files: &[serde_json::Value], default_mod_id: i64) -> Vec<NexusModFile> {
    fn category_name(id: i64) -> &'static str {
        match id {
            1 => "main",
            2 => "update",
            3 => "optional",
            4 => "old_version",
            5 => "miscellaneous",
            6 => "deleted",
            7 => "archived",
            _ => "unknown",
        }
    }

    files
        .iter()
        .filter_map(|f| {
            Some(NexusModFile {
                mod_id: f
                    .get("mod_id")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(default_mod_id),
                file_id: f.get("file_id")?.as_i64()?,
                name: f.get("name")?.as_str().unwrap_or("").to_string(),
                version: f.get("version")?.as_str().unwrap_or("").to_string(),
                file_name: f.get("file_name")?.as_str().unwrap_or("").to_string(),
                size_kb: f.get("size_kb").and_then(|v| v.as_i64()).unwrap_or(0),
                description: f
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                category: category_name(f.get("category_id").and_then(|v| v.as_i64()).unwrap_or(0))
                    .to_string(),
            })
        })
        .collect()
}

/// A parsed `nxm://` link handed to the application by the browser / OS.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NXMLink {
    pub game_slug: String,
    pub mod_id: i64,
    pub file_id: i64,
    pub key: Option<String>,
    pub expires: Option<String>,
}

impl NXMLink {
    /// Parse an `nxm://` URL into its components.
    ///
    /// Expected format:
    /// `nxm://<game>/mods/<mod_id>/files/<file_id>?key=xxx&expires=xxx`
    pub fn parse(url: &str) -> Result<Self> {
        // url::Url does not recognise `nxm` as a scheme with authority,
        // so we swap it for `http` to leverage its parser.
        let normalised = if let Some(stripped) = url.strip_prefix("nxm://") {
            format!("http://{}", stripped)
        } else {
            return Err(NexusError::InvalidNxmLink(format!(
                "URL does not start with nxm://: {url}"
            )));
        };

        let parsed = Url::parse(&normalised)?;

        // Host is the game slug.
        let game_slug = parsed
            .host_str()
            .ok_or_else(|| NexusError::InvalidNxmLink("missing game slug".into()))?
            .to_string();

        // Path segments: ["mods", "<mod_id>", "files", "<file_id>"]
        let segments: Vec<&str> = parsed
            .path_segments()
            .ok_or_else(|| NexusError::InvalidNxmLink("missing path segments".into()))?
            .collect();

        if segments.len() < 4 || segments[0] != "mods" || segments[2] != "files" {
            return Err(NexusError::InvalidNxmLink(format!(
                "unexpected path structure: {url}"
            )));
        }

        let mod_id: i64 = segments[1]
            .parse()
            .map_err(|_| NexusError::InvalidNxmLink(format!("invalid mod_id: {}", segments[1])))?;

        let file_id: i64 = segments[3]
            .parse()
            .map_err(|_| NexusError::InvalidNxmLink(format!("invalid file_id: {}", segments[3])))?;

        // Optional query parameters.
        let mut key: Option<String> = None;
        let mut expires: Option<String> = None;

        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "key" => key = Some(v.into_owned()),
                "expires" => expires = Some(v.into_owned()),
                _ => {}
            }
        }

        Ok(Self {
            game_slug,
            mod_id,
            file_id,
            key,
            expires,
        })
    }
}

/// Query input for checking mod updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModUpdateQuery {
    pub local_mod_id: i64,
    pub nexus_mod_id: i64,
    pub nexus_file_id: Option<i64>,
    pub mod_name: String,
    pub current_version: String,
}

/// Result of an update check for a single mod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModUpdateInfo {
    pub mod_id: i64,
    pub nexus_mod_id: i64,
    pub mod_name: String,
    pub current_version: String,
    pub latest_version: String,
    pub latest_file_name: String,
    pub latest_file_id: i64,
}

/// A single CDN download link returned by the Nexus Mods API.
#[derive(Clone, Debug, Deserialize)]
pub struct DownloadLink {
    #[serde(rename = "URI")]
    pub uri: String,
    pub name: String,
    pub short_name: String,
}

/// Mod info returned from NexusMods browse/search endpoints.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NexusModInfo {
    pub mod_id: i64,
    pub name: String,
    pub summary: String,
    pub description: Option<String>,
    pub author: String,
    pub category_id: i64,
    pub version: String,
    pub endorsement_count: i64,
    pub unique_downloads: i64,
    pub picture_url: Option<String>,
    pub updated_at: Option<String>,
    pub created_at: Option<String>,
    pub available: bool,
    pub adult_content: bool,
}

fn parse_nexus_mod(v: &serde_json::Value) -> Option<NexusModInfo> {
    Some(NexusModInfo {
        mod_id: v.get("mod_id").and_then(|x| x.as_i64())?,
        name: v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        summary: v
            .get("summary")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        description: v
            .get("description")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        author: v
            .get("author")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        category_id: v.get("category_id").and_then(|x| x.as_i64()).unwrap_or(0),
        version: v
            .get("version")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        endorsement_count: v
            .get("endorsement_count")
            .and_then(|x| x.as_i64())
            .unwrap_or(0),
        unique_downloads: v
            .get("mod_unique_downloads")
            .and_then(|x| x.as_i64())
            .or_else(|| v.get("unique_downloads").and_then(|x| x.as_i64()))
            .unwrap_or(0),
        picture_url: v
            .get("picture_url")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        updated_at: v
            .get("updated_timestamp")
            .and_then(|x| x.as_i64())
            .map(|ts| {
                chrono::DateTime::from_timestamp(ts, 0)
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_default()
            })
            .or_else(|| {
                v.get("updated_time")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
            }),
        created_at: v
            .get("created_timestamp")
            .and_then(|x| x.as_i64())
            .map(|ts| {
                chrono::DateTime::from_timestamp(ts, 0)
                    .map(|dt| dt.format("%Y-%m-%d").to_string())
                    .unwrap_or_default()
            })
            .or_else(|| {
                v.get("created_time")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
            }),
        available: v.get("available").and_then(|x| x.as_bool()).unwrap_or(true),
        adult_content: v
            .get("contains_adult_content")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
    })
}

// ---------------------------------------------------------------------------
// Rate limit tracking
// ---------------------------------------------------------------------------

/// Backoff after a 429: the larger of a numeric `Retry-After` (seconds) and
/// `base_wait_secs`, capped at `MAX_COOLDOWN`. HTTP-date or unparseable
/// values fall back to `base_wait_secs`.
pub(crate) fn backoff_for_429(retry_after: Option<&str>, base_wait_secs: u64) -> Duration {
    let server = retry_after
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Duration::from_secs(server.max(base_wait_secs)).min(MAX_COOLDOWN)
}

/// Send a NexusMods API request that doesn't go through a `NexusClient`
/// (GraphQL helpers, Wabbajack download links, collection bundle links)
/// through the shared rate-limit gate.
pub(crate) async fn send_gated(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    SHARED_RATE_LIMIT.send(request).await
}

/// `send_gated`, but gives up as soon as `cancel` is set, whether still
/// queued at the gate or just admitted. Returns `Ok(None)` when cancelled;
/// the request is then never sent.
pub(crate) async fn send_gated_unless_cancelled(
    request: reqwest::RequestBuilder,
    cancel: &AtomicBool,
) -> Result<Option<reqwest::Response>> {
    SHARED_RATE_LIMIT.send_unless_cancelled(request, cancel).await
}

/// Whether `url` is a NexusMods API endpoint (and so must go through the
/// gate), as opposed to a CDN or other download host.
pub(crate) fn is_nexus_api_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("api.nexusmods.com")))
        .unwrap_or(false)
}

/// Minimum spacing between NexusMods API requests, app-wide.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on a 429 cooldown, whatever `Retry-After` says. Keeps a
/// hostile or garbled header from overflowing `Instant` or parking the app.
const MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);
/// Longest a request will queue at the gate (or sleep before a 429 retry).
/// Beyond this it fails fast with `RateLimited` instead of piling up.
pub(crate) const MAX_GATE_WAIT: Duration = Duration::from_secs(60);
/// Most requests allowed to sleep at the gate at once. Further callers fail
/// fast, so a runaway caller can't build an unbounded queue of waiters.
const MAX_GATE_WAITERS: usize = 64;
/// How often a cancellable request queued at the gate checks its cancel flag.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The one rate-limit gate shared by every `NexusClient` in the process.
/// Commands build a fresh client per call, so per-client state would never
/// see another command's requests or 429s (issue #243).
static SHARED_RATE_LIMIT: LazyLock<Arc<RateLimitState>> =
    LazyLock::new(|| Arc::new(RateLimitState::new()));

#[derive(Default)]
struct GateState {
    /// Earliest instant the next request may be sent.
    next_slot: Option<Instant>,
    /// Set by a 429: nobody sends before this instant.
    cooldown_until: Option<Instant>,
    /// Requests currently sleeping at the gate.
    waiters: usize,
    /// Slots held by sleeping requests (slot -> count), in current time.
    pending: BTreeMap<Instant, usize>,
    /// Total time the queue has been pushed back by cooldowns. A waiter's
    /// slot is `reserved slot + (shift_total now - shift_total at reserve)`.
    shift_total: Duration,
    /// Future slots given back by cancelled waiters, handed out again
    /// before extending the tail so a cancellation doesn't delay others.
    free_slots: BTreeSet<Instant>,
    /// When the gate last let a request through; always the latest key of
    /// `recent_sends`.
    last_sent: Option<Instant>,
    /// Recent admission times (time -> count), so handing back any of them,
    /// in any order, restores `last_sent` to the latest admission that
    /// remains. Keeps everything within `MIN_REQUEST_INTERVAL` of the newest
    /// plus the latest one before that; anything older can't affect
    /// `earliest_send` any more.
    recent_sends: BTreeMap<Instant, usize>,
}

impl GateState {
    fn mark_sent(&mut self, now: Instant) {
        *self.recent_sends.entry(now).or_insert(0) += 1;
        if let Some(cutoff) = now.checked_sub(MIN_REQUEST_INTERVAL) {
            let recent = self.recent_sends.split_off(&cutoff);
            let anchor = self.recent_sends.pop_last();
            self.recent_sends = recent;
            if let Some((at, count)) = anchor {
                self.recent_sends.insert(at, count);
            }
        }
        self.last_sent = self.recent_sends.last_key_value().map(|(&t, _)| t);
    }

    /// Forget an admission that was never sent.
    fn unmark_sent(&mut self, sent_at: Instant) {
        if let Some(count) = self.recent_sends.get_mut(&sent_at) {
            *count -= 1;
            if *count == 0 {
                self.recent_sends.remove(&sent_at);
            }
            self.last_sent = self.recent_sends.last_key_value().map(|(&t, _)| t);
        }
    }

    fn remove_pending(&mut self, slot: Instant) {
        if let Some(count) = self.pending.get_mut(&slot) {
            *count -= 1;
            if *count == 0 {
                self.pending.remove(&slot);
            }
        }
    }

    /// Earliest instant anything may be sent: not before `now`, not inside a
    /// cooldown, and at least `MIN_REQUEST_INTERVAL` after the last send.
    fn earliest_send(&self, now: Instant) -> Instant {
        let mut earliest = now;
        if let Some(until) = self.cooldown_until {
            earliest = earliest.max(until);
        }
        if let Some(last) = self.last_sent {
            earliest = earliest.max(last + MIN_REQUEST_INTERVAL);
        }
        earliest
    }

    /// If the queue's head is before `target`, move every queued slot (and
    /// the free slots and the tail) back by the same amount so the head lands
    /// on `target`. Keeps waiters in order and spaced. Used for a new
    /// cooldown and for slots that went overdue (system sleep, runtime stall)
    /// so they don't all fire at once.
    fn shift_queue_to(&mut self, target: Instant) {
        let Some((&head, _)) = self.pending.first_key_value() else {
            return;
        };
        if head >= target {
            return;
        }
        let delta = target - head;
        self.pending = std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(slot, count)| (slot + delta, count))
            .collect();
        self.free_slots = std::mem::take(&mut self.free_slots)
            .into_iter()
            .map(|slot| slot + delta)
            .collect();
        self.next_slot = self.next_slot.map(|next| next + delta);
        self.shift_total += delta;
    }
}

/// Outcome of asking the gate for a send slot.
#[derive(Debug, PartialEq)]
enum Admission {
    /// Send at this instant (may be now).
    Go(Instant),
    /// Rejected; the gate is blocked for at least this long.
    Reject(Duration),
}

/// A send slot `throttle` handed out. If the request is then not sent,
/// `unadmit` gives it back.
#[derive(Debug)]
struct Admitted {
    /// Slot as reserved, before any later cooldown shift.
    slot: Instant,
    /// `shift_total` at reservation time.
    shift: Duration,
    /// When the gate recorded the send (`last_sent`).
    sent_at: Instant,
}

/// Tracks NexusMods API rate limit state from response headers and gates
/// requests: 1 request/second spacing plus a shared cooldown after a 429.
struct RateLimitState {
    hourly_remaining: AtomicI64,
    daily_remaining: AtomicI64,
    gate: Mutex<GateState>,
}

/// Held while a request sleeps until its slot. Dropping it removes the
/// waiter from the queue and, unless the slot was used to send, gives the
/// slot back.
struct WaiterGuard<'a> {
    state: &'a RateLimitState,
    /// Slot as reserved, before any later cooldown shift.
    slot: Instant,
    /// `shift_total` at reservation time.
    shift: Duration,
    /// When the slot was reserved; total wait is capped at `MAX_GATE_WAIT`.
    reserved_at: Instant,
    used: bool,
}

impl WaiterGuard<'_> {
    fn current_slot(&self, gate: &GateState) -> Instant {
        self.slot + gate.shift_total.saturating_sub(self.shift)
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut gate = self.state.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.waiters = gate.waiters.saturating_sub(1);
        // A used slot already left `pending` in `on_wake`.
        if !self.used {
            let slot = self.current_slot(&gate);
            gate.remove_pending(slot);
            release_slot(&mut gate, slot);
        }
    }
}

/// What a waiter does when its sleep ends.
#[derive(Debug, PartialEq)]
enum Wake {
    /// Its slot was pushed back (cooldown, or re-spacing after the queue
    /// went overdue); sleep until this instant.
    Sleep(Instant),
    /// A cooldown pushed its slot past `MAX_GATE_WAIT` from when it queued;
    /// give the slot back and fail with `RateLimited` (slot is this far off).
    Reject(Duration),
    /// Send now.
    Go,
}

/// Return an unused slot: roll the tail back if it was the last one handed
/// out (along with any free slots now at the tail), otherwise remember it
/// as a hole for the next caller.
fn release_slot(gate: &mut GateState, slot: Instant) {
    if gate.next_slot == Some(slot + MIN_REQUEST_INTERVAL) {
        let mut tail = slot;
        while let Some(&last) = gate.free_slots.last() {
            if last + MIN_REQUEST_INTERVAL != tail {
                break;
            }
            gate.free_slots.remove(&last);
            tail = last;
        }
        gate.next_slot = Some(tail);
    } else {
        gate.free_slots.insert(slot);
    }
}

impl RateLimitState {
    fn new() -> Self {
        Self {
            hourly_remaining: AtomicI64::new(-1), // -1 = unknown
            daily_remaining: AtomicI64::new(-1),
            gate: Mutex::new(GateState::default()),
        }
    }

    #[cfg(test)]
    fn reserve(&self, now: Instant) -> Admission {
        self.reserve_with_shift(now).0
    }

    /// Reserve the next send slot at or after `now`. Slots are handed out one
    /// `MIN_REQUEST_INTERVAL` apart, so concurrent callers are serialized
    /// instead of all firing when a shared wait ends. Also returns
    /// `shift_total` at reservation time. Slots that need a wait are recorded
    /// in `pending` until the waiter's guard drops.
    fn reserve_with_shift(&self, now: Instant) -> (Admission, Duration) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let earliest = gate.earliest_send(now);
        // Waiters that went overdue keep their place ahead of this caller.
        gate.shift_queue_to(earliest);
        // Free slots before `earliest` can't be used any more.
        gate.free_slots = gate.free_slots.split_off(&earliest);
        let hole = gate.free_slots.first().copied();
        let slot = hole.unwrap_or_else(|| gate.next_slot.map_or(earliest, |n| n.max(earliest)));
        let wait = slot.saturating_duration_since(now);
        if wait > MAX_GATE_WAIT || (!wait.is_zero() && gate.waiters >= MAX_GATE_WAITERS) {
            return (Admission::Reject(wait), gate.shift_total);
        }
        match hole {
            Some(h) => {
                gate.free_slots.remove(&h);
            }
            None => gate.next_slot = Some(slot + MIN_REQUEST_INTERVAL),
        }
        if wait.is_zero() {
            gate.mark_sent(now);
        } else {
            gate.waiters += 1;
            *gate.pending.entry(slot).or_insert(0) += 1;
        }
        (Admission::Go(slot), gate.shift_total)
    }

    /// Whether a 429 cooldown is still running at `now`.
    #[cfg(test)]
    fn cooling_down(&self, now: Instant) -> bool {
        let gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.cooldown_until.is_some_and(|until| until > now)
    }

    /// Decide what a waiter does when its sleep ends at `now`.
    ///
    /// A due slot doesn't mean "send": after a system sleep or a stalled
    /// runtime several slots can be overdue at once. The queue is re-spaced
    /// from the real send time first, so only the head goes now and the rest
    /// follow `MIN_REQUEST_INTERVAL` apart, in order.
    fn on_wake(&self, waiter: &WaiterGuard<'_>, now: Instant) -> Wake {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = waiter.current_slot(&gate);
        if slot <= now {
            let earliest = gate.earliest_send(now);
            gate.shift_queue_to(earliest);
            slot = waiter.current_slot(&gate);
        }
        if slot.saturating_duration_since(waiter.reserved_at) > MAX_GATE_WAIT {
            Wake::Reject(slot.saturating_duration_since(now))
        } else if slot > now {
            Wake::Sleep(slot)
        } else {
            // Leave the queue now, under the same lock, so the next waiter
            // is spaced from this send. The caller must mark the guard used.
            gate.remove_pending(slot);
            gate.mark_sent(now);
            Wake::Go
        }
    }

    /// Record a 429: block every client until `now + wait` (capped at
    /// `MAX_COOLDOWN`). Never shortens a cooldown that is already longer.
    fn note_rate_limited(&self, now: Instant, wait: Duration) {
        let until = now + wait.min(MAX_COOLDOWN);
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.cooldown_until.is_none_or(|current| current < until) {
            gate.cooldown_until = Some(until);
        }
        // Push the whole queue back so its head lands on the end of the
        // cooldown, instead of the waiters caught by it requeueing behind
        // everyone else.
        let until = gate.cooldown_until.unwrap_or(until);
        gate.shift_queue_to(until);
    }

    fn rejected(&self, wait: Duration) -> NexusError {
        NexusError::RateLimited {
            retry_after: wait.as_secs_f64().ceil() as u64,
            hourly_remaining: self.hourly_remaining_value(),
            daily_remaining: self.daily_remaining_value(),
        }
    }

    /// Wait for a send slot. Fails fast with `RateLimited` when the gate is
    /// blocked longer than `MAX_GATE_WAIT` or too many requests are queued.
    async fn throttle(&self) -> Result<Admitted> {
        let now = Instant::now();
        let (admission, shift) = self.reserve_with_shift(now);
        let slot = match admission {
            Admission::Go(slot) => slot,
            Admission::Reject(wait) => {
                log::debug!(
                    "NexusMods request rejected by shared rate-limit gate ({}s left)",
                    wait.as_secs()
                );
                return Err(self.rejected(wait));
            }
        };
        if slot <= now {
            return Ok(Admitted {
                slot,
                shift,
                sent_at: now,
            });
        }
        let mut waiter = WaiterGuard {
            state: self,
            slot,
            shift,
            reserved_at: now,
            used: false,
        };
        let mut target = slot;
        loop {
            tokio::time::sleep_until(tokio::time::Instant::from_std(target)).await;
            let now = Instant::now();
            match self.on_wake(&waiter, now) {
                // A 429, or re-spacing after the queue went overdue, moved
                // our slot back.
                Wake::Sleep(next) => target = next,
                Wake::Go => {
                    waiter.used = true;
                    return Ok(Admitted {
                        slot,
                        shift,
                        sent_at: now,
                    });
                }
                // Dropping the guard gives the slot back.
                Wake::Reject(wait) => return Err(self.rejected(wait)),
            }
        }
    }

    /// Send `request` through the gate: wait for a slot, record the rate-limit
    /// headers, and start the shared cooldown on a 429. The response is
    /// returned as-is; callers handle its status.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.throttle().await?;
        self.send_admitted(request).await
    }

    /// `send`, checking `cancel` while queued at the gate and again right
    /// before sending. Returns `Ok(None)` without sending when cancelled.
    /// Dropping the queued `throttle` gives its slot back to the gate.
    async fn send_unless_cancelled(
        &self,
        request: reqwest::RequestBuilder,
        cancel: &AtomicBool,
    ) -> Result<Option<reqwest::Response>> {
        let cancelled = async {
            while !cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
            }
        };
        let admitted = tokio::select! {
            biased;
            () = cancelled => return Ok(None),
            admitted = self.throttle() => admitted,
        };
        if !self.settle_admission(admitted, cancel)? {
            return Ok(None);
        }
        self.send_admitted(request).await.map(Some)
    }

    /// Decide whether to send after `throttle` finished, re-checking `cancel`
    /// in case it was set meanwhile. Cancellation wins over a gate rejection
    /// (so callers report cancelled, not failed), and an admitted slot that
    /// won't be used goes back to the gate.
    fn settle_admission(&self, admitted: Result<Admitted>, cancel: &AtomicBool) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            if let Ok(admitted) = admitted {
                self.unadmit(&admitted);
            }
            return Ok(false);
        }
        admitted.map(|_| true)
    }

    /// Give back an admission that was never used to send, so it doesn't
    /// space later requests as if it had been. `last_sent` falls back to the
    /// latest admission still standing; the slot is released like a
    /// cancelled waiter's, which leaves later reservations in place.
    fn unadmit(&self, admitted: &Admitted) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.unmark_sent(admitted.sent_at);
        let slot = admitted.slot + gate.shift_total.saturating_sub(admitted.shift);
        release_slot(&mut gate, slot);
    }

    /// Send a request the gate has already admitted.
    async fn send_admitted(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = request.send().await?;
        self.update_from_response(&response);
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let wait = self.on_429(&response, 5);
            log::warn!(
                "NexusMods 429 on {}; pausing all API calls for {}s",
                response.url().path(),
                wait.as_secs()
            );
        }
        Ok(response)
    }

    /// Handle a 429: work out the backoff (the larger of `Retry-After` and
    /// `base_wait_secs`, capped at `MAX_COOLDOWN`) and start the shared
    /// cooldown so every other client waits too. Returns the backoff.
    fn on_429(&self, response: &reqwest::Response, base_wait_secs: u64) -> Duration {
        let header = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok());
        let wait = backoff_for_429(header, base_wait_secs);
        self.note_rate_limited(Instant::now(), wait);
        wait
    }

    /// Parse rate limit headers from a response and update internal state.
    fn update_from_response(&self, response: &reqwest::Response) {
        if let Some(val) = response.headers().get("x-rl-hourly-remaining") {
            if let Ok(s) = val.to_str() {
                if let Ok(n) = s.parse::<i64>() {
                    self.hourly_remaining.store(n, Ordering::Relaxed);
                }
            }
        }
        if let Some(val) = response.headers().get("x-rl-daily-remaining") {
            if let Ok(s) = val.to_str() {
                if let Ok(n) = s.parse::<i64>() {
                    self.daily_remaining.store(n, Ordering::Relaxed);
                }
            }
        }
    }

    /// Get current rate limit info for logging/diagnostics.
    fn hourly_remaining_value(&self) -> i64 {
        self.hourly_remaining.load(Ordering::Relaxed)
    }

    fn daily_remaining_value(&self) -> i64 {
        self.daily_remaining.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Async client for the Nexus Mods v1 REST API.
pub struct NexusClient {
    client: reqwest::Client,
    /// Separate client for file downloads — no `Accept: application/json`,
    /// longer timeouts (10 min per-request + 30s connect).
    download_client: reqwest::Client,
    /// Process-wide gate (`SHARED_RATE_LIMIT`), not per-client state.
    rate_limit: Arc<RateLimitState>,
    /// Hash of the credential header, so cached per-user data (endorsements)
    /// is never served to a different account.
    auth_fingerprint: u64,
    /// When created from OAuth, premium status is known from the JWT claims
    /// and we don't need to hit the v1 REST API (which doesn't support Bearer
    /// tokens reliably for /users/validate.json).
    oauth_premium: Option<bool>,
}

impl NexusClient {
    /// Create a new client using the supplied personal API key.
    ///
    /// Sets all NexusMods-required headers:
    /// - `apikey` - personal API key for authentication
    /// - `User-Agent` - identifies the application
    /// - `Application-Name` - required by NexusMods API TOS
    /// - `Application-Version` - required by NexusMods API TOS
    /// - `Protocol-Version` - NexusMods API protocol version
    pub fn new(api_key: String) -> Self {
        let mut headers = HeaderMap::new();
        // HeaderValue::from_str accepts visible ASCII (0x20..=0x7E) + tab.
        // If the key somehow contains invalid chars, fall back to from_bytes
        // which is more permissive.
        let header_val = HeaderValue::from_str(&api_key)
            .or_else(|_| HeaderValue::from_bytes(api_key.as_bytes()))
            .expect("API key contains non-ASCII bytes");
        headers.insert("apikey", header_val);
        Self::build_with_headers(headers)
    }

    /// Create a new client using an OAuth Bearer access token.
    pub fn with_bearer(access_token: &str) -> Self {
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", access_token);
        if let Ok(val) = HeaderValue::from_str(&bearer) {
            headers.insert(AUTHORIZATION, val);
        }
        Self::build_with_headers(headers)
    }

    /// Create a NexusClient from the current authentication method.
    ///
    /// Returns `Err` if no auth is configured.
    pub fn from_auth_method(method: &crate::oauth::AuthMethod) -> Result<Self> {
        match method {
            crate::oauth::AuthMethod::ApiKey(key) => Ok(Self::new(key.clone())),
            crate::oauth::AuthMethod::OAuth(tokens) => {
                let mut client = Self::with_bearer(&tokens.access_token);
                // Extract premium status from JWT claims so we don't have to
                // hit /users/validate.json (which doesn't support Bearer tokens).
                client.oauth_premium = Some(
                    crate::oauth::parse_user_info(&tokens.access_token)
                        .map(|u| u.is_premium)
                        .unwrap_or(false),
                );
                Ok(client)
            }
            crate::oauth::AuthMethod::None => Err(NexusError::Auth(
                "No NexusMods authentication configured. Sign in via Settings.".to_string(),
            )),
        }
    }

    fn build_with_headers(mut headers: HeaderMap) -> Self {
        let auth_fingerprint = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            headers.get("apikey").map(HeaderValue::as_bytes).hash(&mut hasher);
            headers.get(AUTHORIZATION).map(HeaderValue::as_bytes).hash(&mut hasher);
            hasher.finish()
        };
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        let ua = format!("Corkscrew/{}", env!("CARGO_PKG_VERSION"));
        headers.insert(USER_AGENT, HeaderValue::from_str(&ua).unwrap());

        // NexusMods API compliance headers
        headers.insert("Application-Name", HeaderValue::from_static("Corkscrew"));
        let app_version = HeaderValue::from_str(env!("CARGO_PKG_VERSION"))
            .unwrap_or_else(|_| HeaderValue::from_static("0.0.0"));
        headers.insert("Application-Version", app_version);
        headers.insert("Protocol-Version", HeaderValue::from_static("0.15.5"));

        // API client: 30s timeout for JSON API calls
        let client = reqwest::Client::builder()
            .default_headers(headers.clone())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("failed to build reqwest client");

        // Download client: no Accept: application/json, 10 min per-request
        // timeout, 30s connect timeout.  CDN file downloads can be hundreds of
        // MB and the 30s API timeout was aborting them mid-stream, surfacing as
        // "error decoding response body".
        let mut dl_headers = headers;
        dl_headers.remove(ACCEPT);
        dl_headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        let download_client = reqwest::Client::builder()
            .default_headers(dl_headers)
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .expect("failed to build download client");

        Self {
            client,
            download_client,
            rate_limit: Arc::clone(&SHARED_RATE_LIMIT),
            auth_fingerprint,
            oauth_premium: None,
        }
    }

    // -- helpers -----------------------------------------------------------

    /// Send a GET request, returning a `serde_json::Value` on success or a
    /// `NexusError::Api` on a non-2xx status.
    ///
    /// Includes client-side rate limit throttling (minimum 1s between requests),
    /// response header tracking, and 3-attempt exponential backoff for HTTP 429
    /// (5s, 15s, 45s — overridden by the `Retry-After` header when present).
    async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        // Backoff schedule: 5s, 15s, 45s (then give up). Honor server
        // Retry-After when it asks us to wait longer.
        const BACKOFFS: [u64; 3] = [5, 15, 45];

        let mut last_retry_after: u64 = 0;

        for (attempt, base_wait) in BACKOFFS.iter().copied().enumerate() {
            self.rate_limit.throttle().await?;

            let response = self.client.get(url).send().await?;
            self.rate_limit.update_from_response(&response);
            let status = response.status();

            if status.as_u16() != 429 {
                if !status.is_success() {
                    let message = response
                        .text()
                        .await
                        .unwrap_or_else(|_| "no response body".into());
                    return Err(NexusError::Api {
                        status: status.as_u16(),
                        message,
                    });
                }
                return Ok(response.json().await?);
            }

            let wait = self.rate_limit.on_429(&response, base_wait);
            last_retry_after = wait.as_secs();

            // Last attempt, or the server wants longer than we'll sleep —
            // give up rather than park this request.
            if attempt + 1 == BACKOFFS.len() || wait > MAX_GATE_WAIT {
                break;
            }

            log::warn!(
                "NexusMods API 429 (attempt {}/{}). Retrying after {}s. URL: {}",
                attempt + 1,
                BACKOFFS.len(),
                wait.as_secs(),
                url
            );
            tokio::time::sleep(wait).await;
        }

        Err(NexusError::RateLimited {
            retry_after: last_retry_after,
            hourly_remaining: self.rate_limit.hourly_remaining_value(),
            daily_remaining: self.rate_limit.daily_remaining_value(),
        })
    }

    // -- public API --------------------------------------------------------

    /// Validate the API key and return the user information object.
    pub async fn validate_key(&self) -> Result<serde_json::Value> {
        let url = format!("{NEXUS_API_BASE}/users/validate.json");
        self.get_json(&url).await
    }

    /// Fetch the full NexusMods games list (`GET /v1/games.json`).
    ///
    /// Returns every game NexusMods knows about — ~3000 entries. Used by
    /// the "show uninstalled games" feature to give users the full picture
    /// of supported titles, not just the ~85 covered by the bundled
    /// Vortex extension index.
    pub async fn fetch_games_list(
        &self,
    ) -> Result<Vec<crate::nexus_games_index::NexusGame>> {
        let url = format!("{NEXUS_API_BASE}/games.json");
        let json: serde_json::Value = self.get_json(&url).await?;
        let games: Vec<crate::nexus_games_index::NexusGame> =
            serde_json::from_value(json).map_err(|e| {
                NexusError::ParseError(format!("Failed to parse games list: {e}"))
            })?;
        Ok(games)
    }

    /// Fetch metadata for a single mod.
    pub async fn get_mod(&self, game_slug: &str, mod_id: i64) -> Result<serde_json::Value> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/mods/{mod_id}.json");
        self.get_json(&url).await
    }

    /// List all available files for a mod.
    pub async fn get_mod_files(
        &self,
        game_slug: &str,
        mod_id: i64,
    ) -> Result<Vec<serde_json::Value>> {
        Ok(self.get_mod_files_with_updates(game_slug, mod_id).await?.0)
    }

    /// List all files for a mod together with the page's `file_updates`
    /// chain (`old_file_id` -> `new_file_id` links the author records when
    /// uploading a new version). Update detection follows that chain from
    /// the installed file, so it must not be thrown away.
    pub async fn get_mod_files_with_updates(
        &self,
        game_slug: &str,
        mod_id: i64,
    ) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>)> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/mods/{mod_id}/files.json");
        let json = self.get_json(&url).await?;

        // The API wraps the file list inside `files` and the update chain
        // inside `file_updates`.
        let take = |key: &str| {
            json.get(key)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        };

        Ok((take("files"), take("file_updates")))
    }

    /// Check if the authenticated user has premium/supporter status.
    ///
    /// When the client was created from OAuth (via `from_auth_method`), the
    /// premium status is read directly from the JWT claims — no API call needed.
    /// For API-key clients, falls back to the v1 `/users/validate.json` endpoint.
    pub async fn is_premium(&self) -> bool {
        // Fast path: OAuth premium status was cached at construction time.
        if let Some(premium) = self.oauth_premium {
            return premium;
        }

        // API-key path: hit the v1 REST endpoint.
        match self.validate_key().await {
            Ok(info) => {
                let premium = info
                    .get("is_premium")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let supporter = info
                    .get("is_supporter")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                premium || supporter
            }
            Err(_) => false,
        }
    }

    /// Retrieve CDN download links for a specific file.
    ///
    /// **NexusMods policy:** Free users CANNOT automate downloads. They must
    /// click "Slow Download" on the website, which provides an NXM link with
    /// `key` and `expires` parameters. If key/expires are missing, this
    /// function verifies the user has premium status before proceeding.
    pub async fn get_download_links(
        &self,
        game_slug: &str,
        mod_id: i64,
        file_id: i64,
        key: Option<&str>,
        expires: Option<&str>,
    ) -> Result<Vec<DownloadLink>> {
        let mut url = format!(
            "{NEXUS_API_BASE}/games/{game_slug}/mods/{mod_id}/files/{file_id}/download_link.json"
        );

        // NexusMods compliance: free users MUST provide key/expires from
        // clicking "Slow Download" on the website. Only premium users may
        // request download links without these parameters.
        if (key.is_none() || expires.is_none()) && !self.is_premium().await {
            return Err(NexusError::Api {
                status: 403,
                message: "Free users must download from the NexusMods website. \
                              Please click the download button on the mod page."
                    .to_string(),
            });
        }

        // Attach query parameters when present (properly URL-encoded via `url` crate).
        if let (Some(k), Some(e)) = (key, expires) {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("key", k)
                .append_pair("expires", e)
                .finish();
            url.push('?');
            url.push_str(&query);
        }

        // 3-attempt exponential backoff for HTTP 429.
        const BACKOFFS: [u64; 3] = [5, 15, 45];
        let mut last_retry_after: u64 = 0;

        for (attempt, base_wait) in BACKOFFS.iter().copied().enumerate() {
            self.rate_limit.throttle().await?;

            let response = self.client.get(&url).send().await?;
            self.rate_limit.update_from_response(&response);
            let status = response.status();

            if status.as_u16() != 429 {
                if !status.is_success() {
                    let message = response
                        .text()
                        .await
                        .unwrap_or_else(|_| "no response body".into());
                    return Err(NexusError::Api {
                        status: status.as_u16(),
                        message,
                    });
                }
                let links: Vec<DownloadLink> = response.json().await?;
                if links.is_empty() {
                    return Err(NexusError::NoDownloadLinks);
                }
                return Ok(links);
            }

            let wait = self.rate_limit.on_429(&response, base_wait);
            last_retry_after = wait.as_secs();

            if attempt + 1 == BACKOFFS.len() || wait > MAX_GATE_WAIT {
                break;
            }

            log::warn!(
                "NexusMods 429 on download_link (attempt {}/{}). Retrying after {}s.",
                attempt + 1,
                BACKOFFS.len(),
                wait.as_secs()
            );
            tokio::time::sleep(wait).await;
        }

        Err(NexusError::RateLimited {
            retry_after: last_retry_after,
            hourly_remaining: self.rate_limit.hourly_remaining_value(),
            daily_remaining: self.rate_limit.daily_remaining_value(),
        })
    }

    /// Download a file from a direct CDN URL to `dest`, optionally reporting
    /// progress via `progress_callback(downloaded_bytes, total_bytes)`.
    ///
    /// Returns the full path to the downloaded file.
    pub async fn download_file<F>(
        &self,
        download_url: &str,
        dest: &Path,
        progress_callback: Option<F>,
    ) -> Result<PathBuf>
    where
        F: Fn(u64, u64),
    {
        // Derive the file name from the URL path or fall back to a default.
        let url_file_name = Url::parse(download_url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut seg| seg.next_back().map(|s| s.to_string()))
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "download".to_string());

        // Ensure the destination directory exists.
        tokio::fs::create_dir_all(dest).await?;

        let mut request = self.download_client.get(download_url);

        // Resume partial download if the file already exists.
        let existing_len = tokio::fs::metadata(dest.join(&url_file_name))
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        if existing_len > 0 {
            log::info!(
                "Resuming download of '{}' from byte {}",
                url_file_name,
                existing_len
            );
            request = request.header("Range", format!("bytes={}-", existing_len));
        }

        let response = request.send().await?;
        let status = response.status();

        // 206 Partial Content = resume accepted, 200 OK = server doesn't support Range
        let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT;
        if !status.is_success() && !resumed {
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "no response body".into());
            return Err(NexusError::Api {
                status: status.as_u16(),
                message,
            });
        }

        // Try Content-Disposition header for real filename (more reliable than URL path)
        let file_name = response
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .and_then(|cd| {
                cd.split(';').find_map(|part| {
                    let part = part.trim();
                    if part.to_lowercase().starts_with("filename=") {
                        Some(
                            part[9..] // skip "filename="
                                .trim_matches('"')
                                .trim_matches('\'')
                                .to_string(),
                        )
                    } else {
                        None
                    }
                })
            })
            .filter(|n| !n.is_empty())
            .unwrap_or(url_file_name);

        // Sanitize filename from Content-Disposition to prevent path traversal
        let file_name = file_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&file_name)
            .replace("..", "")
            .to_string();
        let file_name = file_name.trim_matches('.').to_string();
        if file_name.is_empty() {
            return Err(NexusError::Api {
                status: 0,
                message: "Server returned empty or unsafe filename".to_string(),
            });
        }

        let file_path = dest.join(&file_name);

        let content_length = response.content_length().unwrap_or(0);
        let total = if resumed {
            existing_len + content_length
        } else {
            content_length
        };

        let mut file = if resumed {
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(&file_path)
                .await?
        } else {
            tokio::fs::File::create(&file_path).await?
        };

        let mut downloaded: u64 = if resumed { existing_len } else { 0 };
        let mut stream = response.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
            downloaded += chunk.len() as u64;

            if let Some(ref cb) = progress_callback {
                cb(downloaded, total);
            }
        }

        tokio::io::AsyncWriteExt::flush(&mut file).await?;

        Ok(file_path)
    }

    /// Browse mods on NexusMods by category (trending, latest, updated, all).
    ///
    /// When `category` is `"all"`, fetches trending + latest + updated
    /// concurrently and deduplicates by mod_id, returning the combined set.
    pub async fn browse_mods(&self, game_slug: &str, category: &str) -> Result<Vec<NexusModInfo>> {
        if category == "all" {
            // Fetch all three endpoints concurrently for maximum coverage
            let (trending, latest, updated) = tokio::join!(
                self.browse_mods_single(game_slug, "trending"),
                self.browse_mods_single(game_slug, "latest_added"),
                self.browse_mods_single(game_slug, "updated"),
            );

            let mut seen = std::collections::HashSet::new();
            let mut combined = Vec::new();
            for list in [trending, latest, updated] {
                for m in list.unwrap_or_default() {
                    if seen.insert(m.mod_id) {
                        combined.push(m);
                    }
                }
            }
            Ok(combined)
        } else {
            self.browse_mods_single(
                game_slug,
                match category {
                    "latest" => "latest_added",
                    "updated" => "updated",
                    _ => "trending",
                },
            )
            .await
        }
    }

    /// Fetch a single browse endpoint.
    async fn browse_mods_single(
        &self,
        game_slug: &str,
        endpoint: &str,
    ) -> Result<Vec<NexusModInfo>> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/mods/{endpoint}.json");
        let json = self.get_json(&url).await?;

        let mods = json
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| parse_nexus_mod(&v))
            .collect();

        Ok(mods)
    }

    /// Get detailed information for a single mod, returned as NexusModInfo.
    pub async fn get_mod_info(&self, game_slug: &str, mod_id: i64) -> Result<NexusModInfo> {
        let json = self.get_mod(game_slug, mod_id).await?;
        parse_nexus_mod(&json).ok_or_else(|| NexusError::Api {
            status: 0,
            message: "Failed to parse mod info".into(),
        })
    }

    /// Convenience wrapper: resolve an NXM link, fetch CDN URLs, then
    /// download the first available mirror.
    pub async fn download_from_nxm<F>(
        &self,
        nxm: &NXMLink,
        download_dir: &Path,
        progress_callback: Option<F>,
    ) -> Result<PathBuf>
    where
        F: Fn(u64, u64),
    {
        let links = self
            .get_download_links(
                &nxm.game_slug,
                nxm.mod_id,
                nxm.file_id,
                nxm.key.as_deref(),
                nxm.expires.as_deref(),
            )
            .await?;

        let link = links.first().ok_or(NexusError::NoDownloadLinks)?;

        self.download_file(&link.uri, download_dir, progress_callback)
            .await
    }

    // -- Endorsements -------------------------------------------------------

    /// POST JSON to a NexusMods API endpoint.
    async fn post_json(
        &self,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.rate_limit.throttle().await?;

        let mut req = self.client.post(url);
        if let Some(b) = body {
            req = req.json(&b);
        }

        let response = req.send().await?;
        self.rate_limit.update_from_response(&response);
        let status = response.status();

        if status.as_u16() == 429 {
            let wait = self.rate_limit.on_429(&response, 5);
            return Err(NexusError::RateLimited {
                retry_after: wait.as_secs(),
                hourly_remaining: self.rate_limit.hourly_remaining_value(),
                daily_remaining: self.rate_limit.daily_remaining_value(),
            });
        }

        if !status.is_success() {
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "no response body".into());
            return Err(NexusError::Api {
                status: status.as_u16(),
                message,
            });
        }

        Ok(response.json().await?)
    }

    /// Endorse a mod on NexusMods.
    ///
    /// Returns the new endorsement status (e.g., "Endorsed").
    pub async fn endorse_mod(
        &self,
        game_slug: &str,
        mod_id: i64,
        version: Option<&str>,
    ) -> Result<EndorseResponse> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/mods/{mod_id}/endorse.json");
        let body = version.map(|v| serde_json::json!({ "Version": v }));
        let json = self.post_json(&url, body).await?;
        invalidate_endorsements_cache();
        Ok(EndorseResponse {
            status: json
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string(),
            message: json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }

    /// Abstain from endorsing a mod on NexusMods.
    pub async fn abstain_mod(&self, game_slug: &str, mod_id: i64) -> Result<EndorseResponse> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/mods/{mod_id}/abstain.json");
        let json = self.post_json(&url, None).await?;
        invalidate_endorsements_cache();
        Ok(EndorseResponse {
            status: json
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string(),
            message: json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }

    /// `get_user_endorsements`, served from a short-lived app-wide cache.
    ///
    /// The Mods page asks for the full list on every reload; during bulk
    /// updates that became hundreds of requests a minute (issue #243).
    /// Concurrent callers share one in-flight fetch. Errors aren't cached.
    pub async fn get_user_endorsements_cached(&self) -> Result<Vec<UserEndorsement>> {
        let mut cache = ENDORSEMENTS_CACHE.lock().await;
        let generation = ENDORSEMENTS_GENERATION.load(Ordering::Acquire);
        if let Some(hit) = cache
            .as_ref()
            .filter(|c| c.is_fresh(self.auth_fingerprint, generation, Instant::now()))
        {
            return Ok(hit.data.clone());
        }
        let data = self.get_user_endorsements().await?;
        *cache = Some(CachedEndorsements {
            auth_fingerprint: self.auth_fingerprint,
            generation,
            fetched_at: Instant::now(),
            data: data.clone(),
        });
        Ok(data)
    }

    /// Get the user's endorsement list to determine which mods they've endorsed.
    pub async fn get_user_endorsements(&self) -> Result<Vec<UserEndorsement>> {
        let url = format!("{NEXUS_API_BASE}/user/endorsements.json");
        let json = self.get_json(&url).await?;

        let endorsements = json
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        Some(UserEndorsement {
                            mod_id: v.get("mod_id").and_then(|x| x.as_i64())?,
                            domain_name: v.get("domain_name").and_then(|x| x.as_str())?.to_string(),
                            status: v
                                .get("status")
                                .and_then(|x| x.as_str())
                                .unwrap_or("Undecided")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(endorsements)
    }
}

// ---------------------------------------------------------------------------
// Endorsement types
// ---------------------------------------------------------------------------

/// How long a fetched endorsement list is reused.
const ENDORSEMENTS_TTL: Duration = Duration::from_secs(60);

/// Bumped by endorse/abstain so the next read refetches. A counter rather
/// than clearing the cache, so it never waits on an in-flight fetch.
static ENDORSEMENTS_GENERATION: AtomicU64 = AtomicU64::new(0);

static ENDORSEMENTS_CACHE: LazyLock<tokio::sync::Mutex<Option<CachedEndorsements>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));

fn invalidate_endorsements_cache() {
    ENDORSEMENTS_GENERATION.fetch_add(1, Ordering::AcqRel);
}

struct CachedEndorsements {
    auth_fingerprint: u64,
    generation: u64,
    fetched_at: Instant,
    data: Vec<UserEndorsement>,
}

impl CachedEndorsements {
    fn is_fresh(&self, auth_fingerprint: u64, generation: u64, now: Instant) -> bool {
        self.auth_fingerprint == auth_fingerprint
            && self.generation == generation
            && now.saturating_duration_since(self.fetched_at) < ENDORSEMENTS_TTL
    }
}

/// Response from an endorse/abstain API call.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EndorseResponse {
    pub status: String,
    pub message: String,
}

/// A single endorsement entry from the user's endorsement list.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserEndorsement {
    pub mod_id: i64,
    pub domain_name: String,
    /// "Endorsed", "Abstained", or "Undecided"
    pub status: String,
}

// ---------------------------------------------------------------------------
// Game categories (v1 REST API)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NexusCategory {
    pub category_id: i64,
    pub name: String,
    pub parent_category: Option<i64>,
}

impl NexusClient {
    /// Fetch the full category tree for a game from v1 REST API.
    pub async fn get_game_categories(&self, game_slug: &str) -> Result<Vec<NexusCategory>> {
        let url = format!("{NEXUS_API_BASE}/games/{game_slug}/categories.json");
        let json = self.get_json(&url).await?;
        let categories = json
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| {
                Some(NexusCategory {
                    category_id: v.get("category_id").and_then(|x| x.as_i64())?,
                    name: v
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    parent_category: v.get("parent_category").and_then(|x| {
                        let id = x.as_i64().unwrap_or(0);
                        if id == 0 {
                            None
                        } else {
                            Some(id)
                        }
                    }),
                })
            })
            .collect();
        Ok(categories)
    }
}

// ---------------------------------------------------------------------------
// NexusMods v2 GraphQL mod search
// ---------------------------------------------------------------------------

const GRAPHQL_ENDPOINT: &str = "https://api.nexusmods.com/v2/graphql";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NexusSearchResult {
    pub mods: Vec<NexusModInfo>,
    pub total_count: u64,
    pub offset: u32,
    pub has_more: bool,
}

/// Build default headers for standalone GraphQL requests (outside NexusClient).
///
/// If `is_bearer` is true, the token is sent as `Authorization: Bearer {token}`.
/// Otherwise it is sent as the legacy `apikey` header.
pub fn nexus_graphql_headers_ext(token: &str, is_bearer: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if is_bearer {
        let bearer = format!("Bearer {}", token);
        if let Ok(val) = HeaderValue::from_str(&bearer) {
            headers.insert(AUTHORIZATION, val);
        }
    } else if let Ok(val) = HeaderValue::from_str(token) {
        headers.insert("apikey", val);
    }
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    headers.insert("Application-Name", HeaderValue::from_static("Corkscrew"));
    let app_version = HeaderValue::from_str(env!("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| HeaderValue::from_static("0.0.0"));
    headers.insert("Application-Version", app_version);
    headers.insert("Protocol-Version", HeaderValue::from_static("0.15.5"));
    headers
}

/// Build default headers for standalone GraphQL requests — legacy API key version.
fn nexus_graphql_headers(api_key: &str) -> HeaderMap {
    nexus_graphql_headers_ext(api_key, false)
}

/// Run an introspection query against the NexusMods v2 GraphQL API.
/// Returns the raw JSON schema string for development/debugging.
pub async fn graphql_introspect(api_key: &str) -> Result<String> {
    let headers = nexus_graphql_headers(api_key);
    let client = reqwest::Client::builder()
        .user_agent(format!("Corkscrew/{}", env!("CARGO_PKG_VERSION")))
        .default_headers(headers)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(NexusError::Http)?;

    let body = serde_json::json!({
        "query": "{ __schema { queryType { name } types { name kind fields { name type { name kind ofType { name kind } } args { name type { name kind } } } } } }"
    });

    let response = send_gated(client.post(GRAPHQL_ENDPOINT).json(&body)).await?;

    let text = response.text().await.map_err(NexusError::Http)?;
    Ok(text)
}

/// Search mods via GraphQL with explicit auth type.
#[allow(clippy::too_many_arguments)]
pub async fn graphql_search_mods_ext(
    token: &str,
    is_bearer: bool,
    game_domain: &str,
    search_text: Option<&str>,
    sort_by: Option<&str>,
    sort_dir: Option<&str>,
    count: u32,
    offset: u32,
    include_adult: bool,
    category_id: Option<i64>,
    author: Option<&str>,
    updated_since: Option<&str>,
    min_downloads: Option<i64>,
    min_endorsements: Option<i64>,
) -> Result<NexusSearchResult> {
    let headers = nexus_graphql_headers_ext(token, is_bearer);
    graphql_search_mods_with_headers(
        headers,
        game_domain,
        search_text,
        sort_by,
        sort_dir,
        count,
        offset,
        include_adult,
        category_id,
        author,
        updated_since,
        min_downloads,
        min_endorsements,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn graphql_search_mods(
    api_key: &str,
    game_domain: &str,
    search_text: Option<&str>,
    sort_by: Option<&str>,
    sort_dir: Option<&str>,
    count: u32,
    offset: u32,
    include_adult: bool,
    category_id: Option<i64>,
    author: Option<&str>,
    updated_since: Option<&str>,
    min_downloads: Option<i64>,
    min_endorsements: Option<i64>,
) -> Result<NexusSearchResult> {
    let headers = nexus_graphql_headers(api_key);
    graphql_search_mods_with_headers(
        headers,
        game_domain,
        search_text,
        sort_by,
        sort_dir,
        count,
        offset,
        include_adult,
        category_id,
        author,
        updated_since,
        min_downloads,
        min_endorsements,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn graphql_search_mods_with_headers(
    headers: HeaderMap,
    game_domain: &str,
    search_text: Option<&str>,
    sort_by: Option<&str>,
    sort_dir: Option<&str>,
    count: u32,
    offset: u32,
    include_adult: bool,
    category_id: Option<i64>,
    author: Option<&str>,
    updated_since: Option<&str>,
    min_downloads: Option<i64>,
    min_endorsements: Option<i64>,
) -> Result<NexusSearchResult> {
    let client = reqwest::Client::builder()
        .user_agent(format!("Corkscrew/{}", env!("CARGO_PKG_VERSION")))
        .default_headers(headers)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(NexusError::Http)?;

    // Build GraphQL variables using NexusMods v2 filter/sort schema.
    // Filters use array-of-objects format: [{ "value": ..., "op": "EQUALS" }]
    // Sorts use named-field format: [{ "endorsements": { "direction": "DESC" } }]
    let mut filter = serde_json::Map::new();
    filter.insert(
        "gameDomainName".into(),
        serde_json::json!([{ "value": game_domain, "op": "EQUALS" }]),
    );
    if let Some(text) = search_text {
        if !text.is_empty() {
            filter.insert(
                "name".into(),
                serde_json::json!([{ "value": text, "op": "WILDCARD" }]),
            );
        }
    }
    if !include_adult {
        filter.insert(
            "adultContent".into(),
            serde_json::json!([{ "value": false, "op": "EQUALS" }]),
        );
    }
    if let Some(cat_id) = category_id {
        filter.insert(
            "categoryId".into(),
            serde_json::json!([{ "value": cat_id, "op": "EQUALS" }]),
        );
    }
    if let Some(auth) = author {
        if !auth.is_empty() {
            filter.insert(
                "author".into(),
                serde_json::json!([{ "value": format!("*{}*", auth), "op": "WILDCARD" }]),
            );
        }
    }
    if let Some(since) = updated_since {
        if !since.is_empty() {
            filter.insert(
                "updatedAt".into(),
                serde_json::json!([{ "value": since, "op": "GT" }]),
            );
        }
    }
    if let Some(min_dl) = min_downloads {
        filter.insert(
            "downloads".into(),
            serde_json::json!([{ "value": min_dl, "op": "GT" }]),
        );
    }
    if let Some(min_end) = min_endorsements {
        filter.insert(
            "endorsements".into(),
            serde_json::json!([{ "value": min_end, "op": "GT" }]),
        );
    }
    filter.insert("op".into(), serde_json::json!("AND"));

    let sort_field = sort_by.unwrap_or("endorsements");
    let sort_direction = sort_dir.unwrap_or("DESC");

    let query = r#"
        query SearchMods($filter: ModsFilter, $sort: [ModsSort!], $count: Int, $offset: Int) {
            mods(filter: $filter, sort: $sort, count: $count, offset: $offset) {
                nodes {
                    modId
                    name
                    summary
                    author
                    modCategory { id }
                    version
                    endorsements
                    downloads
                    pictureUrl
                    updatedAt
                    createdAt
                    adultContent
                    status
                }
                totalCount
            }
        }
    "#;

    // Build sort object: { "<field_name>": { "direction": "DESC" } }
    let mut sort_obj = serde_json::Map::new();
    sort_obj.insert(
        sort_field.to_string(),
        serde_json::json!({ "direction": sort_direction }),
    );

    let variables = serde_json::json!({
        "filter": filter,
        "sort": [sort_obj],
        "count": count,
        "offset": offset,
    });

    let body = serde_json::json!({
        "query": query,
        "variables": variables,
    });

    let response = send_gated(client.post(GRAPHQL_ENDPOINT).json(&body)).await?;

    let status = response.status();
    let json: serde_json::Value = response.json().await.map_err(NexusError::Http)?;

    if !status.is_success() {
        return Err(NexusError::Api {
            status: status.as_u16(),
            message: format!("GraphQL error: {}", json),
        });
    }

    // Check for GraphQL errors
    if let Some(errors) = json.get("errors") {
        if let Some(arr) = errors.as_array() {
            if !arr.is_empty() {
                let messages: Vec<String> = arr
                    .iter()
                    .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
                    .map(String::from)
                    .collect();
                return Err(NexusError::Api {
                    status: 0,
                    message: format!("GraphQL errors: {}", messages.join("; ")),
                });
            }
        }
    }

    // Parse response data
    let data = json.get("data").ok_or(NexusError::Api {
        status: 0,
        message: "No 'data' field in GraphQL response".into(),
    })?;

    let mods_data = data.get("mods").ok_or(NexusError::Api {
        status: 0,
        message: "No 'mods' field in GraphQL response — mod search may not be available".into(),
    })?;

    let nodes = mods_data
        .get("nodes")
        .and_then(|n| n.as_array())
        .cloned()
        .unwrap_or_default();

    let total_count = mods_data
        .get("totalCount")
        .and_then(|n| n.as_u64())
        .unwrap_or(0);

    let mods: Vec<NexusModInfo> = nodes
        .into_iter()
        .filter_map(|v| {
            Some(NexusModInfo {
                mod_id: v.get("modId").and_then(|x| x.as_i64())?,
                name: v
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                summary: v
                    .get("summary")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                description: None, // GraphQL search doesn't return full description
                author: v
                    .get("author")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                category_id: v
                    .get("modCategory")
                    .and_then(|c| c.get("id"))
                    .and_then(|x| x.as_i64())
                    .unwrap_or(0),
                version: v
                    .get("version")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                endorsement_count: v.get("endorsements").and_then(|x| x.as_i64()).unwrap_or(0),
                unique_downloads: v.get("downloads").and_then(|x| x.as_i64()).unwrap_or(0),
                picture_url: v
                    .get("pictureUrl")
                    .and_then(|x| x.as_str())
                    .map(String::from),
                updated_at: v
                    .get("updatedAt")
                    .and_then(|x| x.as_str())
                    .map(String::from),
                created_at: v
                    .get("createdAt")
                    .and_then(|x| x.as_str())
                    .map(String::from),
                available: v
                    .get("status")
                    .and_then(|x| x.as_str())
                    .map(|s| s == "published")
                    .unwrap_or(true),
                adult_content: v
                    .get("adultContent")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
            })
        })
        .collect();

    let has_more = (offset as u64 + mods.len() as u64) < total_count;

    Ok(NexusSearchResult {
        mods,
        total_count,
        offset,
        has_more,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_nxm_link_full() {
        let url = "nxm://skyrimspecialedition/mods/12345/files/67890?key=abc123&expires=1700000000";
        let link = NXMLink::parse(url).unwrap();

        assert_eq!(link.game_slug, "skyrimspecialedition");
        assert_eq!(link.mod_id, 12345);
        assert_eq!(link.file_id, 67890);
        assert_eq!(link.key.as_deref(), Some("abc123"));
        assert_eq!(link.expires.as_deref(), Some("1700000000"));
    }

    #[test]
    fn parse_nxm_link_without_query() {
        let url = "nxm://fallout4/mods/100/files/200";
        let link = NXMLink::parse(url).unwrap();

        assert_eq!(link.game_slug, "fallout4");
        assert_eq!(link.mod_id, 100);
        assert_eq!(link.file_id, 200);
        assert!(link.key.is_none());
        assert!(link.expires.is_none());
    }

    #[test]
    fn parse_nxm_link_bad_scheme() {
        let result = NXMLink::parse("https://nexusmods.com/whatever");
        assert!(result.is_err());
    }

    #[test]
    fn parse_nxm_link_bad_path() {
        let result = NXMLink::parse("nxm://skyrim/wrong/12345/path/67890");
        assert!(result.is_err());
    }

    // -- shared rate-limit gate (issue #243) --------------------------------

    #[test]
    fn every_client_shares_one_rate_limit_gate() {
        let a = NexusClient::new("key-a".into());
        let b = NexusClient::with_bearer("token-b");
        let c = NexusClient::from_auth_method(&crate::oauth::AuthMethod::ApiKey("key-c".into()))
            .unwrap();
        assert!(Arc::ptr_eq(&a.rate_limit, &b.rate_limit));
        assert!(Arc::ptr_eq(&a.rate_limit, &c.rate_limit));
        assert!(Arc::ptr_eq(&a.rate_limit, &SHARED_RATE_LIMIT));
    }

    #[test]
    fn auth_fingerprint_differs_per_credential() {
        let a1 = NexusClient::new("key-a".into());
        let a2 = NexusClient::new("key-a".into());
        let b = NexusClient::new("key-b".into());
        let bearer = NexusClient::with_bearer("key-a");
        assert_eq!(a1.auth_fingerprint, a2.auth_fingerprint);
        assert_ne!(a1.auth_fingerprint, b.auth_fingerprint);
        assert_ne!(a1.auth_fingerprint, bearer.auth_fingerprint);
    }

    #[test]
    fn gate_spaces_concurrent_requests_one_second_apart() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        assert_eq!(gate.reserve(now), Admission::Go(now));
        assert_eq!(gate.reserve(now), Admission::Go(now + MIN_REQUEST_INTERVAL));
        assert_eq!(gate.reserve(now), Admission::Go(now + 2 * MIN_REQUEST_INTERVAL));
    }

    #[test]
    fn cooldown_from_one_429_blocks_every_caller_and_releases_them_spaced() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(30));
        assert!(gate.cooling_down(now));
        let until = now + Duration::from_secs(30);
        // Waiters are released one per interval after the cooldown, not all at once.
        assert_eq!(gate.reserve(now), Admission::Go(until));
        assert_eq!(gate.reserve(now), Admission::Go(until + MIN_REQUEST_INTERVAL));
        assert!(!gate.cooling_down(until));
    }

    #[test]
    fn long_cooldown_fails_fast_instead_of_queueing() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(600));
        assert_eq!(gate.reserve(now), Admission::Reject(Duration::from_secs(600)));
        // Rejections don't consume slots or count as waiters.
        assert_eq!(gate.gate.lock().unwrap().waiters, 0);
        assert!(gate.gate.lock().unwrap().next_slot.is_none());
    }

    #[test]
    fn waiter_cap_rejects_runaway_fan_out() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(1));
        let mut admitted = 0;
        let mut rejected = 0;
        for _ in 0..1_650 {
            match gate.reserve(now) {
                Admission::Go(_) => admitted += 1,
                Admission::Reject(_) => rejected += 1,
            }
        }
        assert!(admitted <= MAX_GATE_WAITERS);
        assert_eq!(admitted + rejected, 1_650);
        assert!(rejected > 1_500);
    }

    #[test]
    fn cooldown_is_never_shortened_and_is_capped() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(40));
        gate.note_rate_limited(now, Duration::from_secs(5));
        assert_eq!(
            gate.gate.lock().unwrap().cooldown_until,
            Some(now + Duration::from_secs(40))
        );
        gate.note_rate_limited(now, Duration::MAX);
        assert_eq!(gate.gate.lock().unwrap().cooldown_until, Some(now + MAX_COOLDOWN));
    }

    #[test]
    fn backoff_for_429_handles_retry_after_safely() {
        assert_eq!(backoff_for_429(Some("30"), 5), Duration::from_secs(30));
        assert_eq!(backoff_for_429(Some(" 2 "), 5), Duration::from_secs(5));
        assert_eq!(backoff_for_429(Some("0"), 15), Duration::from_secs(15));
        assert_eq!(backoff_for_429(None, 15), Duration::from_secs(15));
        assert_eq!(backoff_for_429(Some("-1"), 5), Duration::from_secs(5));
        assert_eq!(
            backoff_for_429(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 5),
            Duration::from_secs(5)
        );
        assert_eq!(backoff_for_429(Some("18446744073709551615"), 5), MAX_COOLDOWN);
    }

    #[tokio::test]
    async fn throttle_waits_out_shared_cooldown_then_proceeds() {
        let gate = RateLimitState::new();
        gate.note_rate_limited(Instant::now(), Duration::from_millis(200));
        let started = Instant::now();
        gate.throttle().await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(190));
        assert_eq!(gate.gate.lock().unwrap().waiters, 0);
    }

    /// A request that fails with a connection error if it is ever sent.
    fn unsendable_request() -> reqwest::RequestBuilder {
        reqwest::Client::new().get("http://127.0.0.1:1/")
    }

    #[tokio::test]
    async fn cancel_while_queued_at_gate_sends_nothing() {
        let gate = RateLimitState::new();
        gate.note_rate_limited(Instant::now(), Duration::from_secs(30));
        let token = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&token);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let sent = gate
            .send_unless_cancelled(unsendable_request(), &token)
            .await
            .unwrap();
        assert!(sent.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        // The abandoned slot went back to the gate.
        let state = gate.gate.lock().unwrap();
        assert_eq!(state.waiters, 0);
        assert!(state.pending.is_empty());
        assert!(state.last_sent.is_none());
    }

    #[tokio::test]
    async fn cancelled_request_is_not_sent_even_when_gate_is_open() {
        let gate = RateLimitState::new();
        let token = AtomicBool::new(true);
        let sent = gate
            .send_unless_cancelled(unsendable_request(), &token)
            .await
            .unwrap();
        assert!(sent.is_none());
        assert!(gate.gate.lock().unwrap().last_sent.is_none());
    }

    #[tokio::test]
    async fn uncancelled_request_goes_through_the_gate() {
        let gate = RateLimitState::new();
        let token = AtomicBool::new(false);
        // Sent: the connection to the closed port fails.
        assert!(matches!(
            gate.send_unless_cancelled(unsendable_request(), &token).await,
            Err(NexusError::Http(_))
        ));
        assert!(gate.gate.lock().unwrap().last_sent.is_some());
    }

    #[test]
    fn cancel_wins_over_gate_rejection() {
        let gate = RateLimitState::new();
        let cancel = AtomicBool::new(true);
        let rejected = Err(gate.rejected(Duration::from_secs(90)));
        assert!(matches!(gate.settle_admission(rejected, &cancel), Ok(false)));
        // Without a cancel the rejection still surfaces.
        let cancel = AtomicBool::new(false);
        let rejected = Err(gate.rejected(Duration::from_secs(90)));
        assert!(matches!(
            gate.settle_admission(rejected, &cancel),
            Err(NexusError::RateLimited { .. })
        ));
    }

    #[tokio::test]
    async fn admission_suppressed_by_cancel_is_given_back() {
        let gate = RateLimitState::new();
        let admitted = gate.throttle().await.unwrap();
        let cancel = AtomicBool::new(true);
        assert!(!gate.settle_admission(Ok(admitted), &cancel).unwrap());
        {
            let state = gate.gate.lock().unwrap();
            assert!(state.last_sent.is_none());
        }
        // The next request goes straight through instead of waiting a second.
        let res = tokio::time::timeout(Duration::from_millis(200), gate.throttle()).await;
        assert!(matches!(res, Ok(Ok(_))));
    }

    #[test]
    fn unadmit_keeps_concurrent_reservations() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let (admission, shift) = gate.reserve_with_shift(now);
        assert_eq!(admission, Admission::Go(now));
        // Another request queued behind the admission before it was dropped.
        let later = now + Duration::from_millis(10);
        let next = now + MIN_REQUEST_INTERVAL;
        assert_eq!(gate.reserve(later), Admission::Go(next));
        gate.unadmit(&Admitted {
            slot: now,
            shift,
            sent_at: now,
        });
        {
            let state = gate.gate.lock().unwrap();
            assert!(state.last_sent.is_none());
            assert_eq!(state.pending.get(&next), Some(&1));
            assert_eq!(state.next_slot, Some(next + MIN_REQUEST_INTERVAL));
        }
        // A new caller still lands after the queued one, never on top of it.
        assert_eq!(
            gate.reserve(later),
            Admission::Go(next + MIN_REQUEST_INTERVAL)
        );
    }

    #[test]
    fn unadmit_keeps_a_newer_send() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let (admission, shift) = gate.reserve_with_shift(now);
        assert_eq!(admission, Admission::Go(now));
        // Another request was admitted and sent after this one.
        let later = now + MIN_REQUEST_INTERVAL;
        assert_eq!(gate.reserve(later), Admission::Go(later));
        gate.unadmit(&Admitted {
            slot: now,
            shift,
            sent_at: now,
        });
        let state = gate.gate.lock().unwrap();
        assert_eq!(state.last_sent, Some(later));
        assert_eq!(state.next_slot, Some(later + MIN_REQUEST_INTERVAL));
    }

    /// A genuine send, then admissions A and B, both handed back. Returns the
    /// gate, the genuine send time and A's/B's admissions.
    fn sent_then_two_admissions() -> (RateLimitState, Instant, Admitted, Admitted) {
        let gate = RateLimitState::new();
        let t0 = Instant::now();
        assert_eq!(gate.reserve(t0), Admission::Go(t0));
        let mut admitted = Vec::new();
        for i in 1..=2 {
            let at = t0 + i * MIN_REQUEST_INTERVAL;
            let (admission, shift) = gate.reserve_with_shift(at);
            assert_eq!(admission, Admission::Go(at));
            admitted.push(Admitted {
                slot: at,
                shift,
                sent_at: at,
            });
        }
        let b = admitted.pop().unwrap();
        let a = admitted.pop().unwrap();
        (gate, t0, a, b)
    }

    #[test]
    fn unadmit_in_admission_order_restores_the_real_last_send() {
        let (gate, t0, a, b) = sent_then_two_admissions();
        gate.unadmit(&a);
        assert_eq!(gate.gate.lock().unwrap().last_sent, Some(b.sent_at));
        gate.unadmit(&b);
        assert_eq!(gate.gate.lock().unwrap().last_sent, Some(t0));
        // Spacing comes from the real send only: the next caller goes now.
        let now = t0 + 2 * MIN_REQUEST_INTERVAL;
        assert_eq!(gate.reserve(now), Admission::Go(now));
    }

    #[test]
    fn unadmit_in_reverse_order_restores_the_real_last_send() {
        let (gate, t0, a, b) = sent_then_two_admissions();
        gate.unadmit(&b);
        assert_eq!(gate.gate.lock().unwrap().last_sent, Some(a.sent_at));
        gate.unadmit(&a);
        assert_eq!(gate.gate.lock().unwrap().last_sent, Some(t0));
        let now = t0 + 2 * MIN_REQUEST_INTERVAL;
        assert_eq!(gate.reserve(now), Admission::Go(now));
    }

    #[test]
    fn unadmit_keeps_a_live_send_between_cancelled_admissions() {
        let (gate, _, a, b) = sent_then_two_admissions();
        // C is admitted and really sent after B.
        let c = b.sent_at + MIN_REQUEST_INTERVAL;
        assert_eq!(gate.reserve(c), Admission::Go(c));
        gate.unadmit(&a);
        gate.unadmit(&b);
        let state = gate.gate.lock().unwrap();
        assert_eq!(state.last_sent, Some(c));
        assert_eq!(state.next_slot, Some(c + MIN_REQUEST_INTERVAL));
    }

    #[tokio::test]
    async fn throttle_rejects_with_rate_limited_during_long_cooldown() {
        let gate = RateLimitState::new();
        gate.note_rate_limited(Instant::now(), Duration::from_secs(300));
        match gate.throttle().await {
            Err(NexusError::RateLimited { retry_after, .. }) => {
                assert!((299..=300).contains(&retry_after))
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancelled_waiter_releases_its_waiter_count_and_slot() {
        let gate = RateLimitState::new();
        gate.note_rate_limited(Instant::now(), Duration::from_secs(30));
        let res = tokio::time::timeout(Duration::from_millis(20), gate.throttle()).await;
        assert!(res.is_err());
        let state = gate.gate.lock().unwrap();
        assert_eq!(state.waiters, 0);
        // The cancelled request's slot was the tail, so it was rolled back.
        assert_eq!(state.next_slot, state.cooldown_until);
        assert!(state.free_slots.is_empty());
        assert!(state.pending.is_empty());
    }

    #[test]
    fn new_429_shifts_sleeping_waiters_in_order_instead_of_requeueing_them() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(2));
        let first = now + Duration::from_secs(2);
        let mut guards = Vec::new();
        for i in 0..3 {
            let (admission, shift) = gate.reserve_with_shift(now);
            let slot = first + i * MIN_REQUEST_INTERVAL;
            assert_eq!(admission, Admission::Go(slot));
            guards.push(WaiterGuard {
                state: &gate,
                slot,
                shift,
                reserved_at: now,
                used: false,
            });
        }

        // A 429 at now+1s asks for 30s: the first waiter's slot (now+2s)
        // falls inside the new cooldown.
        let t429 = now + Duration::from_secs(1);
        gate.note_rate_limited(t429, Duration::from_secs(30));
        let until = t429 + Duration::from_secs(30);

        // The queue moves back as a block: same order, same spacing, the
        // head on the end of the cooldown.
        for (i, guard) in guards.iter().enumerate() {
            let expected = until + i as u32 * MIN_REQUEST_INTERVAL;
            assert_eq!(gate.on_wake(guard, guard.slot), Wake::Sleep(expected));
            assert_eq!(gate.on_wake(guard, expected), Wake::Go);
        }
        // A newcomer queues after the existing waiters, not before them.
        assert_eq!(gate.reserve(t429), Admission::Go(until + 3 * MIN_REQUEST_INTERVAL));

        for guard in &mut guards {
            guard.used = true;
        }
        drop(guards);
        // Only the newcomer is still queued.
        let state = gate.gate.lock().unwrap();
        assert_eq!(
            state.pending.keys().copied().collect::<Vec<_>>(),
            vec![until + 3 * MIN_REQUEST_INTERVAL]
        );
        assert_eq!(state.waiters, 1);
    }

    #[test]
    fn cancelled_shifted_waiter_returns_its_shifted_slot() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(2));
        let (_, shift) = gate.reserve_with_shift(now);
        let guard = WaiterGuard {
            state: &gate,
            slot: now + Duration::from_secs(2),
            shift,
            reserved_at: now,
            used: false,
        };
        gate.note_rate_limited(now, Duration::from_secs(30));
        drop(guard);
        let state = gate.gate.lock().unwrap();
        assert!(state.pending.is_empty());
        assert_eq!(state.waiters, 0);
        assert_eq!(state.next_slot, Some(now + Duration::from_secs(30)));
    }

    #[test]
    fn long_429_while_queued_rejects_waiters_instead_of_parking_them() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(2));
        let mut guards = Vec::new();
        for i in 0..3 {
            let (admission, shift) = gate.reserve_with_shift(now);
            let slot = now + Duration::from_secs(2) + i * MIN_REQUEST_INTERVAL;
            assert_eq!(admission, Admission::Go(slot));
            guards.push(WaiterGuard {
                state: &gate,
                slot,
                shift,
                reserved_at: now,
                used: false,
            });
        }

        // A 15-minute Retry-After arrives while all three sleep.
        let t429 = now + Duration::from_secs(1);
        gate.note_rate_limited(t429, MAX_COOLDOWN);
        let until = t429 + MAX_COOLDOWN;

        // Each one is rejected when it wakes at its original slot, not
        // parked until the cooldown ends.
        for (i, guard) in guards.iter().enumerate() {
            let shifted = until + i as u32 * MIN_REQUEST_INTERVAL;
            assert_eq!(
                gate.on_wake(guard, guard.slot),
                Wake::Reject(shifted.duration_since(guard.slot))
            );
        }

        // Rejected waiters give back their slots and waiter places, and the
        // queue end rolls back to the cooldown end, so nobody behind them
        // inherits the dead slots.
        drop(guards);
        {
            let state = gate.gate.lock().unwrap();
            assert!(state.pending.is_empty());
            assert!(state.free_slots.is_empty());
            assert_eq!(state.waiters, 0);
            assert_eq!(state.next_slot, Some(until));
        }
        // After the cooldown the gate serves requests straight away.
        assert_eq!(gate.reserve(until), Admission::Go(until));
    }

    #[test]
    fn cumulative_shifts_past_cap_reject_even_if_each_was_short() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(10));
        let (admission, shift) = gate.reserve_with_shift(now);
        assert_eq!(admission, Admission::Go(now + Duration::from_secs(10)));
        let guard = WaiterGuard {
            state: &gate,
            slot: now + Duration::from_secs(10),
            shift,
            reserved_at: now,
            used: false,
        };
        // 40s, then 45s later another 40s: each under the cap, together over it.
        gate.note_rate_limited(now + Duration::from_secs(5), Duration::from_secs(40));
        assert_eq!(
            gate.on_wake(&guard, now + Duration::from_secs(10)),
            Wake::Sleep(now + Duration::from_secs(45))
        );
        gate.note_rate_limited(now + Duration::from_secs(45), Duration::from_secs(40));
        assert!(matches!(
            gate.on_wake(&guard, now + Duration::from_secs(45)),
            Wake::Reject(_)
        ));
    }

    #[tokio::test]
    async fn queued_throttle_fails_fast_when_long_429_arrives() {
        let gate = Arc::new(RateLimitState::new());
        gate.note_rate_limited(Instant::now(), Duration::from_millis(100));
        let waiter = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move { gate.throttle().await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        gate.note_rate_limited(Instant::now(), MAX_COOLDOWN);
        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter must not be parked for the cooldown")
            .unwrap();
        assert!(matches!(result, Err(NexusError::RateLimited { .. })));
        assert!(started.elapsed() < Duration::from_secs(1));
        let state = gate.gate.lock().unwrap();
        assert_eq!(state.waiters, 0);
        assert!(state.pending.is_empty());
    }

    /// Reserve `n` queued slots at `now` (behind a cooldown so none is
    /// admitted immediately) and return their guards.
    fn queue_waiters(gate: &RateLimitState, now: Instant, n: u32) -> Vec<WaiterGuard<'_>> {
        gate.note_rate_limited(now, Duration::from_secs(1));
        (0..n)
            .map(|i| {
                let (admission, shift) = gate.reserve_with_shift(now);
                let slot = now + Duration::from_secs(1) + i * MIN_REQUEST_INTERVAL;
                assert_eq!(admission, Admission::Go(slot));
                WaiterGuard {
                    state: gate,
                    slot,
                    shift,
                    reserved_at: now,
                    used: false,
                }
            })
            .collect()
    }

    /// Wake every guard at `at` (in `order`); send the ones told `Go`.
    fn wake_all(
        gate: &RateLimitState,
        guards: &mut [WaiterGuard<'_>],
        order: &[usize],
        at: Instant,
    ) -> Vec<usize> {
        let mut sent = Vec::new();
        for &i in order {
            if guards[i].used {
                continue;
            }
            if gate.on_wake(&guards[i], at) == Wake::Go {
                guards[i].used = true;
                sent.push(i);
            }
        }
        sent
    }

    #[test]
    fn overdue_waiters_waking_together_are_re_spaced_in_order() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let mut guards = queue_waiters(&gate, now, 4);
        // The machine sleeps: all four slots (now+1s..now+4s) are long past
        // when the waiters wake, at the same instant and out of order.
        let resume = now + Duration::from_secs(20);
        let sent = wake_all(&gate, &mut guards, &[2, 3, 0, 1], resume);
        assert_eq!(sent, vec![0], "only the head may send immediately");

        // The rest were re-spaced from the real send time, in queue order.
        for (i, guard) in guards.iter().enumerate().skip(1) {
            let expected = resume + i as u32 * MIN_REQUEST_INTERVAL;
            assert_eq!(gate.on_wake(guard, resume), Wake::Sleep(expected));
        }
        // Each then goes at its own re-spaced time, one per interval.
        for i in 1..4u32 {
            let at = resume + i * MIN_REQUEST_INTERVAL;
            assert_eq!(wake_all(&gate, &mut guards, &[3, 2, 1], at), vec![i as usize]);
        }
        // A newcomer at resume queues behind all of them.
        assert_eq!(gate.reserve(resume), Admission::Go(resume + 4 * MIN_REQUEST_INTERVAL));
    }

    #[test]
    fn newcomer_after_stall_queues_behind_overdue_waiters() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let mut guards = queue_waiters(&gate, now, 2);
        let resume = now + Duration::from_secs(20);
        // The newcomer runs before either overdue waiter has been polled.
        assert_eq!(gate.reserve(resume), Admission::Go(resume + 2 * MIN_REQUEST_INTERVAL));
        assert_eq!(wake_all(&gate, &mut guards, &[1, 0], resume), vec![0]);
        assert_eq!(
            gate.on_wake(&guards[1], resume),
            Wake::Sleep(resume + MIN_REQUEST_INTERVAL)
        );
    }

    #[test]
    fn overdue_re_spacing_respects_cap_and_returns_slots() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let mut guards = queue_waiters(&gate, now, 3);
        // Woken 59.5s after queueing: the head sends; the others' re-spaced
        // slots would put them past MAX_GATE_WAIT, so they fail fast.
        let resume = now + Duration::from_millis(59_500);
        assert_eq!(wake_all(&gate, &mut guards, &[0], resume), vec![0]);
        assert!(matches!(gate.on_wake(&guards[1], resume), Wake::Reject(_)));
        assert!(matches!(gate.on_wake(&guards[2], resume), Wake::Reject(_)));
        drop(guards);
        let state = gate.gate.lock().unwrap();
        assert!(state.pending.is_empty());
        assert_eq!(state.waiters, 0);
        assert!(state.free_slots.is_empty());
        assert_eq!(state.next_slot, Some(resume + MIN_REQUEST_INTERVAL));
    }

    #[test]
    fn overdue_waiter_does_not_send_inside_a_cooldown() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        let mut guards = queue_waiters(&gate, now, 1);
        let resume = now + Duration::from_secs(20);
        // Set the cooldown directly so the queue isn't shifted with it: the
        // overdue waiter must still be re-spaced to the cooldown end.
        let until = resume + Duration::from_secs(5);
        gate.gate.lock().unwrap().cooldown_until = Some(until);
        assert_eq!(wake_all(&gate, &mut guards, &[0], resume), Vec::<usize>::new());
        assert_eq!(gate.on_wake(&guards[0], resume), Wake::Sleep(until));
    }

    #[tokio::test]
    async fn waiter_caught_by_new_429_sends_at_cooldown_end_ahead_of_later_waiters() {
        let gate = Arc::new(RateLimitState::new());
        let start = Instant::now();
        gate.note_rate_limited(start, Duration::from_millis(100));
        let spawn_waiter = |gate: Arc<RateLimitState>| {
            tokio::spawn(async move {
                gate.throttle().await.unwrap();
                Instant::now()
            })
        };
        let first = spawn_waiter(Arc::clone(&gate));
        tokio::time::sleep(Duration::from_millis(10)).await;
        let second = spawn_waiter(Arc::clone(&gate));
        tokio::time::sleep(Duration::from_millis(40)).await;
        // 429 while both sleep; the first waiter's slot is inside it.
        gate.note_rate_limited(Instant::now(), Duration::from_millis(300));
        let first_at = first.await.unwrap();
        let second_at = second.await.unwrap();
        assert!(first_at < second_at, "waiters must keep their order");
        let first_wait = first_at.duration_since(start);
        assert!(first_wait >= Duration::from_millis(340), "{first_wait:?}");
        // Requeueing behind the second waiter would have taken ~2s.
        assert!(first_wait < Duration::from_millis(900), "{first_wait:?}");
        assert!(second_at.duration_since(first_at) >= Duration::from_millis(990));
        assert!(gate.gate.lock().unwrap().pending.is_empty());
    }

    #[test]
    fn released_tail_slot_rolls_back_next_slot() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(10));
        let start = now + Duration::from_secs(10);
        let slots: Vec<Instant> = (0..3)
            .map(|_| match gate.reserve(now) {
                Admission::Go(slot) => slot,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        {
            let mut state = gate.gate.lock().unwrap();
            release_slot(&mut state, slots[2]);
            assert_eq!(state.next_slot, Some(slots[2]));
            assert!(state.free_slots.is_empty());
        }
        assert_eq!(gate.reserve(now), Admission::Go(start + 2 * MIN_REQUEST_INTERVAL));
    }

    #[test]
    fn released_middle_slot_is_reused_before_the_tail() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(10));
        let start = now + Duration::from_secs(10);
        for i in 0..3 {
            assert_eq!(gate.reserve(now), Admission::Go(start + i * MIN_REQUEST_INTERVAL));
        }
        release_slot(&mut gate.gate.lock().unwrap(), start + MIN_REQUEST_INTERVAL);
        // The hole is handed out first, then the tail continues unchanged.
        assert_eq!(gate.reserve(now), Admission::Go(start + MIN_REQUEST_INTERVAL));
        assert_eq!(gate.reserve(now), Admission::Go(start + 3 * MIN_REQUEST_INTERVAL));
    }

    #[test]
    fn releasing_middle_then_tail_collapses_both() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.note_rate_limited(now, Duration::from_secs(10));
        let start = now + Duration::from_secs(10);
        for _ in 0..3 {
            gate.reserve(now);
        }
        let mut state = gate.gate.lock().unwrap();
        release_slot(&mut state, start + MIN_REQUEST_INTERVAL);
        release_slot(&mut state, start + 2 * MIN_REQUEST_INTERVAL);
        assert_eq!(state.next_slot, Some(start + MIN_REQUEST_INTERVAL));
        assert!(state.free_slots.is_empty());
    }

    #[test]
    fn stale_free_slots_are_dropped() {
        let gate = RateLimitState::new();
        let now = Instant::now();
        gate.gate.lock().unwrap().free_slots.insert(now);
        gate.gate.lock().unwrap().next_slot = Some(now + Duration::from_secs(5));
        let later = now + Duration::from_secs(2);
        assert_eq!(gate.reserve(later), Admission::Go(now + Duration::from_secs(5)));
        assert!(gate.gate.lock().unwrap().free_slots.is_empty());
    }

    /// Minimal one-shot HTTP server that answers every request with `reply`
    /// and counts connections.
    async fn canned_server(
        reply: &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}/v2/graphql"), hits)
    }

    #[tokio::test]
    async fn gated_send_feeds_429_retry_after_into_shared_cooldown() {
        let (url, hits) = canned_server(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let gate = RateLimitState::new();
        let before = Instant::now();
        let response = gate.send(reqwest::Client::new().post(&url)).await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let until = gate.gate.lock().unwrap().cooldown_until.unwrap();
        assert!(until >= before + Duration::from_secs(30));
        // The next caller is held behind the cooldown.
        match gate.reserve(Instant::now()) {
            Admission::Go(slot) => assert!(slot >= until),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn gated_send_rejects_without_sending_during_long_cooldown() {
        let (url, hits) =
            canned_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
        let gate = RateLimitState::new();
        gate.note_rate_limited(Instant::now(), Duration::from_secs(300));
        let err = gate.send(reqwest::Client::new().post(&url)).await.unwrap_err();
        assert!(matches!(err, NexusError::RateLimited { .. }));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn nexus_api_url_detection() {
        assert!(is_nexus_api_url("https://api.nexusmods.com/v1/games/x/mods/1/files/2/download_link.json"));
        assert!(is_nexus_api_url("https://API.nexusmods.com/v2/graphql"));
        assert!(!is_nexus_api_url("https://supporter-files.nexus-cdn.com/1704/12/file.7z"));
        assert!(!is_nexus_api_url("https://cf-files.nexusmods.com/cdn/x.7z"));
        assert!(!is_nexus_api_url("https://api.nexusmods.com.evil.example/v1"));
        assert!(!is_nexus_api_url("https://evil.example/?u=https://api.nexusmods.com"));
        assert!(!is_nexus_api_url("/v1/collections/x/revisions/1/download_link"));
    }

    #[test]
    fn endorsement_cache_freshness() {
        let now = Instant::now();
        let entry = CachedEndorsements {
            auth_fingerprint: 7,
            generation: 3,
            fetched_at: now,
            data: Vec::new(),
        };
        assert!(entry.is_fresh(7, 3, now + Duration::from_secs(59)));
        assert!(!entry.is_fresh(7, 3, now + ENDORSEMENTS_TTL));
        assert!(!entry.is_fresh(8, 3, now), "other account must not hit");
        assert!(!entry.is_fresh(7, 4, now), "endorse/abstain must invalidate");
    }
}
