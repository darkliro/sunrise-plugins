#![forbid(unsafe_code)]
//! `sunrise-voting`: signed NuVotifier-compatible vote intake with rewards, streaks and parties.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::CommandSpec;
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-voting";
pub const VOTE_SERVICE: &str = "NuVotifier";
pub const MAX_BODY_BYTES: usize = 4096;
pub const MAX_SKEW_MS: u64 = 5 * 60 * 1_000;
pub const MIN_SECRET_BYTES: usize = 16;
pub const MAX_NONCE_LEN: usize = 64;
pub const MAX_USERNAME_LEN: usize = 16;
pub const DAY_MS: u64 = 86_400_000;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Pure SHA-256 over `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;
    let (chunks, remainder) = data.as_chunks::<64>();
    for chunk in chunks {
        sha256_compress(&mut state, chunk);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    let total = if remainder.len() < 56 { 64 } else { 128 };
    tail[total - 8..total].copy_from_slice(&bit_len.to_be_bytes());
    for block in tail[..total].as_chunks::<64>().0 {
        sha256_compress(&mut state, block);
    }
    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Pure HMAC-SHA256 over `message` with `key`.
#[must_use]
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut normalized = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        normalized[..32].copy_from_slice(&hashed);
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; 64];
    let mut outer_pad = [0u8; 64];
    for i in 0..64 {
        inner_pad[i] = normalized[i] ^ 0x36;
        outer_pad[i] = normalized[i] ^ 0x5c;
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend_from_slice(&inner_pad);
    inner.extend_from_slice(message);
    let inner_hash = sha256(&inner);
    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend_from_slice(&outer_pad);
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

/// Constant-time equality for equal-length byte slices.
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(u8::try_from(hi * 16 + lo).ok()?);
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretError {
    Missing,
    SymlinkRejected,
    NotRegularFile,
    InsecurePermissions,
    TooShort,
    Unreadable,
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("vote secret file is missing"),
            Self::SymlinkRejected => f.write_str("vote secret must not be a symlink"),
            Self::NotRegularFile => f.write_str("vote secret must be a regular file"),
            Self::InsecurePermissions => {
                f.write_str("vote secret file must be owner-only (0600) permissions")
            }
            Self::TooShort => f.write_str("vote secret is shorter than 16 bytes"),
            Self::Unreadable => f.write_str("vote secret file could not be read"),
        }
    }
}

impl std::error::Error for SecretError {}

/// HMAC secret whose `Debug` output never exposes the key bytes.
#[derive(Clone)]
pub struct SecretKey(Vec<u8>);

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl SecretKey {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, SecretError> {
        if bytes.len() < MIN_SECRET_BYTES {
            return Err(SecretError::TooShort);
        }
        Ok(Self(bytes))
    }

    fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Loads a vote secret from a `0600` regular non-symlink file, failing closed otherwise.
    pub fn load_file(path: &Path) -> Result<Self, SecretError> {
        let metadata = std::fs::symlink_metadata(path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                SecretError::Missing
            } else {
                SecretError::Unreadable
            }
        })?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(SecretError::SymlinkRejected);
        }
        if !file_type.is_file() {
            return Err(SecretError::NotRegularFile);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(SecretError::InsecurePermissions);
            }
        }
        let bytes = std::fs::read(path).map_err(|_| SecretError::Unreadable)?;
        Self::from_bytes(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Https,
    Http,
    Other,
}

impl Transport {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "https" => Self::Https,
            "http" => Self::Http,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteEnvelope {
    pub service: String,
    pub username: String,
    pub address: String,
    pub timestamp_ms: u64,
    pub nonce: String,
    pub signature: String,
}

impl VoteEnvelope {
    #[must_use]
    pub fn canonical_message(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            self.service, self.username, self.address, self.timestamp_ms, self.nonce
        )
    }

    pub fn sign(&mut self, secret: &SecretKey) {
        let mac = hmac_sha256(secret.as_bytes(), self.canonical_message().as_bytes());
        self.signature = hex_encode(&mac);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VoteRejection {
    BodyTooLarge,
    InsecureTransport,
    MalformedPayload,
    UnknownService,
    InvalidUsername,
    InvalidNonce,
    ExpiredTimestamp,
    FutureTimestamp,
    InvalidSignature,
    ReplayedNonce,
}

impl VoteRejection {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::BodyTooLarge => "BODY_TOO_LARGE",
            Self::InsecureTransport => "INSECURE_TRANSPORT",
            Self::MalformedPayload => "MALFORMED_PAYLOAD",
            Self::UnknownService => "UNKNOWN_SERVICE",
            Self::InvalidUsername => "INVALID_USERNAME",
            Self::InvalidNonce => "INVALID_NONCE",
            Self::ExpiredTimestamp => "EXPIRED_TIMESTAMP",
            Self::FutureTimestamp => "FUTURE_TIMESTAMP",
            Self::InvalidSignature => "INVALID_SIGNATURE",
            Self::ReplayedNonce => "REPLAYED_NONCE",
        }
    }
}

impl fmt::Display for VoteRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for VoteRejection {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteReward {
    pub name: String,
    pub amount: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VoteAccepted {
    pub username: String,
    pub votes: u32,
    pub streak_days: u32,
    pub rewards: Vec<VoteReward>,
    pub total_votes: u64,
    pub party_progress: u64,
    pub party_goal: u64,
    pub party_triggered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VoterRecord {
    pub username: String,
    pub votes: u32,
    pub streak_days: u32,
    pub last_vote_day: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VotingPanelSnapshot {
    pub plugin: String,
    pub total_votes: u64,
    pub rejected_votes: u64,
    pub unique_voters: usize,
    pub reward_grants: u64,
    pub rewards_configured: usize,
    pub party_goal: u64,
    pub party_progress: u64,
    pub parties_triggered: u64,
    pub secret_configured: bool,
    pub max_body_bytes: usize,
    pub max_skew_ms: u64,
}

struct VotingState {
    votes: BTreeMap<String, VoterRecord>,
    nonces: BTreeMap<String, u64>,
    rewards: Vec<VoteReward>,
    total_votes: u64,
    rejected_votes: u64,
    reward_grants: u64,
    party_goal: u64,
    party_progress: u64,
    parties_triggered: u64,
    max_skew_ms: u64,
    revision: u64,
}

pub struct VotingService {
    secret: SecretKey,
    state: Mutex<VotingState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl fmt::Debug for VotingService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VotingService")
            .field("secret", &self.secret)
            .finish_non_exhaustive()
    }
}

impl VotingService {
    #[must_use]
    pub fn new(secret: SecretKey) -> Self {
        Self::with_clock(secret, Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(secret: SecretKey, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            secret,
            state: Mutex::new(VotingState {
                votes: BTreeMap::new(),
                nonces: BTreeMap::new(),
                rewards: vec![
                    VoteReward {
                        name: "coins".to_owned(),
                        amount: 100,
                    },
                    VoteReward {
                        name: "xp".to_owned(),
                        amount: 50,
                    },
                ],
                total_votes: 0,
                rejected_votes: 0,
                reward_grants: 0,
                party_goal: 100,
                party_progress: 0,
                parties_triggered: 0,
                max_skew_ms: MAX_SKEW_MS,
                revision: 0,
            }),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, VotingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_rewards(&self, rewards: Vec<VoteReward>) -> Result<(), &'static str> {
        let mut state = self.lock();
        if rewards
            .iter()
            .any(|reward| reward.name.trim().is_empty() || reward.amount == 0)
        {
            return Err("reward name and amount must be non-zero");
        }
        state.rewards = rewards;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn set_party_goal(&self, goal: u64) -> Result<(), &'static str> {
        if goal == 0 {
            return Err("vote party goal must be at least 1");
        }
        let mut state = self.lock();
        state.party_goal = goal;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn set_max_skew_ms(&self, skew_ms: u64) {
        let mut state = self.lock();
        state.max_skew_ms = skew_ms.max(1_000);
    }

    fn reject(&self, reason: VoteRejection) -> VoteRejection {
        let mut state = self.lock();
        state.rejected_votes = state.rejected_votes.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        reason
    }

    fn prune_nonces(state: &mut VotingState, now_ms: u64) {
        let window = state.max_skew_ms.saturating_mul(2);
        state
            .nonces
            .retain(|_, seen_at| now_ms.saturating_sub(*seen_at) <= window);
    }

    /// Verifies and accepts a signed vote body over the given transport at `now_ms`.
    pub fn submit_vote(
        &self,
        body: &[u8],
        transport: Transport,
        now_ms: u64,
    ) -> Result<VoteAccepted, VoteRejection> {
        if body.len() > MAX_BODY_BYTES {
            return Err(self.reject(VoteRejection::BodyTooLarge));
        }
        if transport != Transport::Https {
            return Err(self.reject(VoteRejection::InsecureTransport));
        }
        let envelope: VoteEnvelope = serde_json::from_slice(body)
            .map_err(|_| self.reject(VoteRejection::MalformedPayload))?;
        if envelope.service != VOTE_SERVICE {
            return Err(self.reject(VoteRejection::UnknownService));
        }
        if !valid_username(&envelope.username) {
            return Err(self.reject(VoteRejection::InvalidUsername));
        }
        if envelope.nonce.is_empty()
            || envelope.nonce.len() > MAX_NONCE_LEN
            || !envelope
                .nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(self.reject(VoteRejection::InvalidNonce));
        }
        let (max_skew, party_goal) = {
            let state = self.lock();
            (state.max_skew_ms, state.party_goal)
        };
        if now_ms > envelope.timestamp_ms && now_ms - envelope.timestamp_ms > max_skew {
            return Err(self.reject(VoteRejection::ExpiredTimestamp));
        }
        if envelope.timestamp_ms > now_ms && envelope.timestamp_ms - now_ms > max_skew {
            return Err(self.reject(VoteRejection::FutureTimestamp));
        }
        let Some(supplied) = hex_decode(&envelope.signature) else {
            return Err(self.reject(VoteRejection::InvalidSignature));
        };
        let expected = hmac_sha256(
            self.secret.as_bytes(),
            envelope.canonical_message().as_bytes(),
        );
        if !constant_time_eq(&supplied, &expected) {
            return Err(self.reject(VoteRejection::InvalidSignature));
        }
        let mut state = self.lock();
        Self::prune_nonces(&mut state, now_ms);
        if state.nonces.contains_key(&envelope.nonce) {
            let rejected = VoteRejection::ReplayedNonce;
            state.rejected_votes = state.rejected_votes.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(rejected);
        }
        state.nonces.insert(envelope.nonce.clone(), now_ms);

        let day = envelope.timestamp_ms / DAY_MS;
        let record = state
            .votes
            .entry(envelope.username.clone())
            .or_insert_with(|| VoterRecord {
                username: envelope.username.clone(),
                votes: 0,
                streak_days: 0,
                last_vote_day: None,
            });
        record.votes = record.votes.saturating_add(1);
        record.streak_days = match record.last_vote_day {
            Some(last) if last == day => record.streak_days.max(1),
            Some(last) if last.saturating_add(1) == day => record.streak_days.saturating_add(1),
            _ => 1,
        };
        record.last_vote_day = Some(day);
        let votes = record.votes;
        let streak_days = record.streak_days;

        state.total_votes = state.total_votes.saturating_add(1);
        let rewards = state.rewards.clone();
        if !rewards.is_empty() {
            state.reward_grants = state.reward_grants.saturating_add(1);
        }
        state.party_progress = state.party_progress.saturating_add(1);
        let party_triggered = state.party_progress >= state.party_goal;
        if party_triggered {
            state.party_progress = 0;
            state.parties_triggered = state.parties_triggered.saturating_add(1);
        }
        let party_progress = state.party_progress;
        state.revision = state.revision.saturating_add(1);
        Ok(VoteAccepted {
            username: envelope.username,
            votes,
            streak_days,
            rewards,
            total_votes: state.total_votes,
            party_progress,
            party_goal,
            party_triggered,
        })
    }

    #[must_use]
    pub fn voter(&self, username: &str) -> Option<VoterRecord> {
        self.lock().votes.get(username).cloned()
    }

    #[must_use]
    pub fn top_voters(&self, limit: usize) -> Vec<VoterRecord> {
        let state = self.lock();
        let mut voters: Vec<VoterRecord> = state.votes.values().cloned().collect();
        voters.sort_by(|a, b| {
            b.votes
                .cmp(&a.votes)
                .then_with(|| a.username.cmp(&b.username))
        });
        voters.truncate(limit);
        voters
    }

    #[must_use]
    pub fn rewards(&self) -> Vec<VoteReward> {
        self.lock().rewards.clone()
    }

    #[must_use]
    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> VotingPanelSnapshot {
        let state = self.lock();
        VotingPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            total_votes: state.total_votes,
            rejected_votes: state.rejected_votes,
            unique_voters: state.votes.len(),
            reward_grants: state.reward_grants,
            rewards_configured: state.rewards.len(),
            party_goal: state.party_goal,
            party_progress: state.party_progress,
            parties_triggered: state.parties_triggered,
            secret_configured: !self.secret.as_bytes().is_empty(),
            max_body_bytes: MAX_BODY_BYTES,
            max_skew_ms: state.max_skew_ms,
        }
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        serde_json::to_string(&self.panel_snapshot()).unwrap_or_else(|_| "{}".to_owned())
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let snapshot = self.panel_snapshot();
        let top: Vec<String> = self
            .top_voters(5)
            .into_iter()
            .map(|voter| {
                format!(
                    "{}: {} vote(s), streak {}",
                    voter.username, voter.votes, voter.streak_days
                )
            })
            .collect();
        let state = self.lock();
        let top = if top.is_empty() {
            vec!["no votes recorded".to_owned()]
        } else {
            top
        };
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Voting"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("total_votes", snapshot.total_votes as f64),
                PanelWidget::metric("rejected_votes", snapshot.rejected_votes as f64),
                PanelWidget::metric("unique_voters", snapshot.unique_voters as f64),
                PanelWidget::metric("party_progress", snapshot.party_progress as f64),
                PanelWidget::metric("parties_triggered", snapshot.parties_triggered as f64),
                PanelWidget::log(top),
            ])
    }
}

fn valid_username(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= MAX_USERNAME_LEN
        && username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[must_use]
pub fn system_clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseVotingPlugin {
    meta: PluginMeta,
    service: Arc<VotingService>,
}

impl SunriseVotingPlugin {
    #[must_use]
    pub fn new(secret: SecretKey) -> Self {
        Self::with_service(Arc::new(VotingService::new(secret)))
    }

    #[must_use]
    pub fn with_service(service: Arc<VotingService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<VotingService> {
        Arc::clone(&self.service)
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        self.service.panel_descriptor()
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        self.service.panel_snapshot_json()
    }
}

impl Plugin for SunriseVotingPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let vote_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("vote")
                .description("Show vote totals and your vote streak")
                .usage("/vote"),
            Box::new(move |_command_ctx, _server, sink| {
                handle_vote_command(&vote_service, sink);
                CommandResult::Ok(None)
            }),
        )?;
        let top_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("votetop")
                .description("Show the top voters")
                .usage("/votetop"),
            Box::new(move |_command_ctx, _server, sink| {
                let snapshot = top_service.panel_snapshot();
                let top = top_service.top_voters(5);
                let body = if top.is_empty() {
                    "No votes recorded yet.".to_owned()
                } else {
                    top.iter()
                        .enumerate()
                        .map(|(i, voter)| {
                            format!("#{} {} ({} votes)", i + 1, voter.username, voter.votes)
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                let message = format!(
                    "[Vote] Top voters ({} total votes): {}",
                    snapshot.total_votes, body
                );
                sink.send_message(&message);
                CommandResult::Ok(Some(message))
            }),
        )?;
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

fn handle_vote_command(
    service: &VotingService,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) {
    let snapshot = service.panel_snapshot();
    let message = format!(
        "[Vote] Total votes: {} | Unique voters: {} | Vote party: {}/{}",
        snapshot.total_votes, snapshot.unique_voters, snapshot.party_progress, snapshot.party_goal
    );
    sink.send_message(&message);
}

#[cfg(test)]
mod tests {
    use super::*;

    trait TestResultExt<T, E> {
        fn unwrap_ok(self) -> T;
        fn unwrap_err_ok(self) -> E;
    }

    impl<T, E: fmt::Display> TestResultExt<T, E> for Result<T, E> {
        fn unwrap_ok(self) -> T {
            match self {
                Ok(value) => value,
                Err(err) => panic!("unexpected error: {err}"),
            }
        }

        fn unwrap_err_ok(self) -> E {
            match self {
                Ok(_) => panic!("expected an error, got Ok"),
                Err(err) => err,
            }
        }
    }
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn test_secret() -> SecretKey {
        ok(SecretKey::from_bytes(
            b"0123456789abcdef-test-secret".to_vec(),
        ))
    }

    fn signed_body(username: &str, nonce: &str, timestamp_ms: u64) -> Vec<u8> {
        let mut envelope = VoteEnvelope {
            service: VOTE_SERVICE.to_owned(),
            username: username.to_owned(),
            address: "203.0.113.7".to_owned(),
            timestamp_ms,
            nonce: nonce.to_owned(),
            signature: String::new(),
        };
        envelope.sign(&test_secret());
        ok(serde_json::to_vec(&envelope))
    }

    fn temp_secret_path(tag: &str) -> PathBuf {
        let unique = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "sunrise-voting-{tag}-{}-{}.key",
            std::process::id(),
            unique.fetch_add(1, Ordering::SeqCst)
        ))
    }

    #[test]
    fn sha256_and_hmac_vectors() {
        let digest = sha256(b"abc");
        assert_eq!(
            hex_encode(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(constant_time_eq(&mac, &mac));
        let mut modified = mac;
        modified[0] ^= 1;
        assert!(!constant_time_eq(&mac, &modified));
    }

    #[test]
    fn secret_file_permissions_and_symlink_fail_closed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let path = temp_secret_path("perm");
        std::fs::write(&path, b"0123456789abcdef-secret").unwrap_ok();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap_ok();
        assert_eq!(
            SecretKey::load_file(&path).unwrap_err_ok(),
            SecretError::InsecurePermissions
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap_ok();
        let loaded = ok(SecretKey::load_file(&path));
        assert_eq!(format!("{loaded:?}"), "SecretKey(<redacted>)");
        let link = temp_secret_path("link");
        symlink(&path, &link).unwrap_ok();
        assert_eq!(
            SecretKey::load_file(&link).unwrap_err_ok(),
            SecretError::SymlinkRejected
        );
        let dir = temp_secret_path("dir");
        std::fs::create_dir(&dir).unwrap_ok();
        assert_eq!(
            SecretKey::load_file(&dir).unwrap_err_ok(),
            SecretError::NotRegularFile
        );
        assert_eq!(
            SecretKey::load_file(&temp_secret_path("missing")).unwrap_err_ok(),
            SecretError::Missing
        );
        let short = temp_secret_path("short");
        std::fs::write(&short, b"tiny").unwrap_ok();
        std::fs::set_permissions(&short, std::fs::Permissions::from_mode(0o600)).unwrap_ok();
        assert_eq!(
            SecretKey::load_file(&short).unwrap_err_ok(),
            SecretError::TooShort
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&short);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn valid_vote_grants_rewards_and_streak() {
        let now = Arc::new(AtomicU64::new(10_000));
        let clock_now = Arc::clone(&now);
        let service = VotingService::with_clock(
            test_secret(),
            Arc::new(move || clock_now.load(Ordering::SeqCst)),
        );
        let accepted = ok(service.submit_vote(
            &signed_body("Alice", "nonce-1", 10_000),
            Transport::Https,
            10_000,
        ));
        assert_eq!(accepted.votes, 1);
        assert_eq!(accepted.streak_days, 1);
        assert_eq!(accepted.rewards.len(), 2);
        assert!(!accepted.party_triggered);
        let next_day = 10_000 + DAY_MS;
        now.store(next_day, Ordering::SeqCst);
        let accepted = ok(service.submit_vote(
            &signed_body("Alice", "nonce-2", next_day),
            Transport::Https,
            next_day,
        ));
        assert_eq!(accepted.votes, 2);
        assert_eq!(accepted.streak_days, 2);
    }

    #[test]
    fn rejects_bad_signature_and_tampering() {
        let service = VotingService::new(test_secret());
        let mut envelope = VoteEnvelope {
            service: VOTE_SERVICE.to_owned(),
            username: "Alice".to_owned(),
            address: "203.0.113.7".to_owned(),
            timestamp_ms: 10_000,
            nonce: "nonce-1".to_owned(),
            signature: "00".repeat(32),
        };
        let bad_sig = ok(serde_json::to_vec(&envelope));
        assert_eq!(
            service
                .submit_vote(&bad_sig, Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InvalidSignature
        );
        envelope.sign(&test_secret());
        let signed = ok(serde_json::to_vec(&envelope));
        let tampered = String::from_utf8(signed)
            .unwrap_ok()
            .replace("Alice", "Mallory");
        assert_eq!(
            service
                .submit_vote(tampered.as_bytes(), Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InvalidSignature
        );
        let non_hex = String::from_utf8(ok(serde_json::to_vec(&VoteEnvelope {
            signature: "zz".to_owned(),
            ..envelope
        })))
        .unwrap_ok();
        assert_eq!(
            service
                .submit_vote(non_hex.as_bytes(), Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InvalidSignature
        );
        assert_eq!(VoteRejection::InvalidSignature.code(), "INVALID_SIGNATURE");
    }

    #[test]
    fn rejects_replay_expiry_future_size_transport_and_malformed() {
        let service = VotingService::new(test_secret());
        let body = signed_body("Alice", "nonce-1", 10_000);
        assert_eq!(
            service
                .submit_vote(&body, Transport::Http, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InsecureTransport
        );
        assert_eq!(
            service
                .submit_vote(&body, Transport::Other, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InsecureTransport
        );
        let oversized = vec![b'a'; MAX_BODY_BYTES + 1];
        assert_eq!(
            service
                .submit_vote(&oversized, Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::BodyTooLarge
        );
        assert_eq!(
            service
                .submit_vote(b"not json", Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::MalformedPayload
        );
        assert_eq!(
            service
                .submit_vote(
                    &signed_body("Alice", "n1", 1_000),
                    Transport::Https,
                    10_000 + MAX_SKEW_MS
                )
                .unwrap_err_ok(),
            VoteRejection::ExpiredTimestamp
        );
        assert_eq!(
            service
                .submit_vote(
                    &signed_body("Alice", "n2", 1_000_000),
                    Transport::Https,
                    10_000
                )
                .unwrap_err_ok(),
            VoteRejection::FutureTimestamp
        );
        ok(service.submit_vote(&body, Transport::Https, 10_000));
        assert_eq!(
            service
                .submit_vote(&body, Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::ReplayedNonce
        );
        let malformed_username = {
            let mut envelope = VoteEnvelope {
                service: VOTE_SERVICE.to_owned(),
                username: "bad name!".to_owned(),
                address: "203.0.113.7".to_owned(),
                timestamp_ms: 10_000,
                nonce: "n3".to_owned(),
                signature: String::new(),
            };
            envelope.sign(&test_secret());
            ok(serde_json::to_vec(&envelope))
        };
        assert_eq!(
            service
                .submit_vote(&malformed_username, Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InvalidUsername
        );
        let unknown_service = String::from_utf8(signed_body("Alice", "n4", 10_000))
            .unwrap_ok()
            .replace(VOTE_SERVICE, "OtherService");
        assert_eq!(
            service
                .submit_vote(unknown_service.as_bytes(), Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::UnknownService
        );
        let bad_nonce = signed_body("Alice", "has space", 10_000);
        assert_eq!(
            service
                .submit_vote(&bad_nonce, Transport::Https, 10_000)
                .unwrap_err_ok(),
            VoteRejection::InvalidNonce
        );
    }

    #[test]
    fn party_counter_and_snapshot_redaction() {
        let service = VotingService::new(test_secret());
        ok(service.set_party_goal(2));
        assert!(service.set_party_goal(0).is_err());
        ok(service.set_rewards(vec![VoteReward {
            name: "diamonds".to_owned(),
            amount: 3,
        }]));
        assert!(
            service
                .set_rewards(vec![VoteReward {
                    name: " ".to_owned(),
                    amount: 1,
                }])
                .is_err()
        );
        ok(service.submit_vote(
            &signed_body("Alice", "a1", 10_000),
            Transport::Https,
            10_000,
        ));
        ok(service.submit_vote(&signed_body("Bob", "b1", 10_000), Transport::Https, 10_000));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.total_votes, 2);
        assert_eq!(snapshot.unique_voters, 2);
        assert_eq!(snapshot.parties_triggered, 1);
        assert_eq!(snapshot.party_progress, 0);
        assert!(snapshot.secret_configured);
        let json = service.panel_snapshot_json();
        assert!(!json.contains("0123456789abcdef"));
        assert!(!json.to_ascii_lowercase().contains("secret\":"));
        assert_eq!(service.top_voters(1)[0].username, "Alice");
        let descriptor_json = format!("{:?}", service.panel_descriptor());
        assert!(!descriptor_json.contains("0123456789abcdef"));
    }

    #[test]
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseVotingPlugin::new(test_secret())))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
