//! Ephemeral presence utilities.
//!
//! `EphemeralStore` is the recommended API: a timestamped, last-write-wins key-value
//! store for transient presence data (cursors, selections, etc.). It supports:
//! - Per-key timeouts: expired entries are skipped by `encode`/`encode_all` and removed
//!   by `remove_outdated`.
//! - Import/export via `encode`/`apply` for syncing between peers.
//! - Subscriptions for both local updates (raw bytes to send) and merged updates.
//!
//! The legacy `Awareness` type remains for backward compatibility but is deprecated in
//! favor of `EphemeralStore`.
use crate::sync::Mutex;
use std::sync::atomic::AtomicI64;
use std::sync::Arc;

use loro_common::FxHashMap;
use loro_common::{LoroValue, PeerID};
use serde::{Deserialize, Deserializer, Serialize};

use crate::change::{get_sys_timestamp, Timestamp};
use crate::{SubscriberSetWithQueue, Subscription};

#[inline]
fn is_expired(now: Timestamp, ts: Timestamp, timeout: Timestamp) -> bool {
    now.saturating_sub(ts) > timeout
}

/// `Awareness` is a structure that tracks the ephemeral state of peers.
///
/// It can be used to synchronize cursor positions, selections, and the names of the peers.
///
/// The state of a specific peer is expected to be removed after a specified timeout. Use
/// `remove_outdated` to eliminate outdated states.
#[derive(Debug, Clone)]
#[deprecated(since = "1.4.6", note = "Use `EphemeralStore` instead.")]
pub struct Awareness {
    peer: PeerID,
    peers: FxHashMap<PeerID, PeerInfo>,
    timeout: i64,
}

#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub state: LoroValue,
    pub counter: i32,
    // This field is generated locally
    pub timestamp: i64,
}

#[derive(Serialize, Deserialize)]
struct EncodedPeerInfo {
    peer: PeerID,
    counter: i32,
    #[serde(deserialize_with = "deserialize_depth_limited_loro_value")]
    record: LoroValue,
}

#[allow(deprecated)]
impl Awareness {
    pub fn new(peer: PeerID, timeout: i64) -> Awareness {
        Awareness {
            peer,
            timeout,
            peers: FxHashMap::default(),
        }
    }

    fn encode_entries<'a>(
        &self,
        entries: impl Iterator<Item = (&'a PeerID, &'a PeerInfo)>,
    ) -> Vec<u8> {
        let now = get_sys_timestamp() as Timestamp;
        let peers_info: Vec<_> = entries
            .filter(|(_, info)| !is_expired(now, info.timestamp, self.timeout))
            .map(|(peer, info)| EncodedPeerInfo {
                peer: *peer,
                record: info.state.clone(),
                counter: info.counter,
            })
            .collect();
        postcard::to_allocvec(&peers_info).unwrap()
    }

    pub fn encode(&self, peers: &[PeerID]) -> Vec<u8> {
        self.encode_entries(
            peers
                .iter()
                .filter_map(|peer| self.peers.get(peer).map(|info| (peer, info))),
        )
    }

    pub fn encode_all(&self) -> Vec<u8> {
        self.encode_entries(self.peers.iter())
    }

    /// Try to apply encoded updates imported from another peer/process.
    ///
    /// Returns (updated, added).
    pub fn try_apply(
        &mut self,
        encoded_peers_info: &[u8],
    ) -> Result<(Vec<PeerID>, Vec<PeerID>), Box<str>> {
        let peers_info: Vec<EncodedPeerInfo> = postcard::from_bytes(encoded_peers_info)
            .map_err(|err| format!("Failed to decode awareness data: {err}").into_boxed_str())?;
        let mut changed_peers = Vec::new();
        let mut added_peers = Vec::new();
        let now = get_sys_timestamp() as Timestamp;
        for peer_info in peers_info {
            match self.peers.get(&peer_info.peer) {
                Some(x) if x.counter >= peer_info.counter || peer_info.peer == self.peer => {
                    // do nothing
                }
                _ => {
                    let old = self.peers.insert(
                        peer_info.peer,
                        PeerInfo {
                            counter: peer_info.counter,
                            state: peer_info.record,
                            timestamp: now,
                        },
                    );
                    if old.is_some() {
                        changed_peers.push(peer_info.peer);
                    } else {
                        added_peers.push(peer_info.peer);
                    }
                }
            }
        }

        Ok((changed_peers, added_peers))
    }

    /// Returns (updated, added)
    pub fn apply(&mut self, encoded_peers_info: &[u8]) -> (Vec<PeerID>, Vec<PeerID>) {
        self.try_apply(encoded_peers_info)
            .expect("Failed to decode awareness data")
    }

    pub fn set_local_state(&mut self, value: impl Into<LoroValue>) {
        self._set_local_state(value.into());
    }

    fn _set_local_state(&mut self, value: LoroValue) {
        let peer = self.peers.entry(self.peer).or_insert_with(|| PeerInfo {
            state: Default::default(),
            counter: 0,
            timestamp: 0,
        });

        peer.state = value;
        peer.counter += 1;
        peer.timestamp = get_sys_timestamp() as Timestamp;
    }

    pub fn get_local_state(&self) -> Option<LoroValue> {
        self.peers.get(&self.peer).map(|x| x.state.clone())
    }

    pub fn remove_outdated(&mut self) -> Vec<PeerID> {
        let now = get_sys_timestamp() as Timestamp;
        let mut removed = Vec::new();
        self.peers.retain(|id, v| {
            if is_expired(now, v.timestamp, self.timeout) {
                removed.push(*id);
                false
            } else {
                true
            }
        });
        loro_common::shrink_map_if_sparse(&mut self.peers, 64);

        removed
    }

    pub fn get_all_states(&self) -> &FxHashMap<PeerID, PeerInfo> {
        &self.peers
    }

    pub fn peer(&self) -> PeerID {
        self.peer
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EphemeralEventTrigger {
    Local,
    Import,
    Timeout,
}

#[derive(Debug, Clone)]
pub struct EphemeralStoreEvent {
    pub by: EphemeralEventTrigger,
    pub added: Arc<Vec<String>>,
    pub updated: Arc<Vec<String>>,
    pub removed: Arc<Vec<String>>,
}

pub type LocalEphemeralCallback = Box<dyn Fn(&Vec<u8>) -> bool + Send + Sync + 'static>;
pub type EphemeralSubscriber = Box<dyn Fn(&EphemeralStoreEvent) -> bool + Send + Sync + 'static>;

/// `EphemeralStore` is a structure that tracks ephemeral key-value state across peers.
///
/// - Use it for syncing lightweight presence/state like cursors, selections, and UI hints.
/// - Each key uses timestamp-based LWW (Last-Write-Wins) conflict resolution.
/// - Timeout unit: milliseconds.
/// - After timeout: entries are considered expired. They are omitted from
///   `encode`/`encode_all`, and calling [`remove_outdated`] will purge them and
///   notify subscribers with `EphemeralEventTrigger::Timeout`.
///
/// In Rust, you are responsible for periodically calling [`remove_outdated`]
/// if you want timed-out entries to be removed and corresponding events to be
/// emitted. In the WASM/TS wrapper, a timer runs automatically while the store
/// is non-empty.
///
/// See: https://loro.dev/docs/tutorial/ephemeral
///
/// # Example
///
/// ```rust
/// use loro_internal::awareness::EphemeralStore;
///
/// let mut store = EphemeralStore::new(1000);
/// store.set("key", "value");
/// let encoded = store.encode("key");
/// let mut store2 = EphemeralStore::new(1000);
/// store.subscribe_local_updates(Box::new(|data| {
///     println!("local update: {:?}", data);
///     true
/// }));
/// store2.apply(&encoded);
/// assert_eq!(store2.get("key"), Some("value".into()));
/// ```
#[derive(Debug, Clone)]
pub struct EphemeralStore {
    inner: Arc<EphemeralStoreInner>,
}

struct EphemeralStoreInner {
    states: Mutex<FxHashMap<String, State>>,
    local_subs: SubscriberSetWithQueue<(), LocalEphemeralCallback, Vec<u8>>,
    subscribers: SubscriberSetWithQueue<(), EphemeralSubscriber, EphemeralStoreEvent>,
    timeout: AtomicI64,
}

impl std::fmt::Debug for EphemeralStoreInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "AwarenessV2 {{ states: {:?}, timeout: {:?} }}",
            self.states, self.timeout
        )
    }
}

#[derive(Serialize, Deserialize)]
struct EncodedState<'a> {
    #[serde(borrow)]
    key: &'a str,
    #[serde(deserialize_with = "deserialize_optional_depth_limited_loro_value")]
    value: Option<LoroValue>,
    timestamp: i64,
}

const EPHEMERAL_VALUE_MAX_DEPTH: usize = 512;

fn deserialize_depth_limited_loro_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<LoroValue, D::Error> {
    LoroValue::deserialize_with_max_depth(deserializer, EPHEMERAL_VALUE_MAX_DEPTH)
}

fn deserialize_optional_depth_limited_loro_value<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LoroValue>, D::Error> {
    struct DepthLimited(LoroValue);
    impl<'de> Deserialize<'de> for DepthLimited {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserialize_depth_limited_loro_value(deserializer).map(Self)
        }
    }
    Option::<DepthLimited>::deserialize(deserializer).map(|value| value.map(|v| v.0))
}

#[derive(Debug, Clone)]
struct State {
    state: Option<LoroValue>,
    timestamp: i64,
}

impl EphemeralStore {
    /// Create a new `EphemeralStore`.
    ///
    /// - `timeout`: inactivity timeout in milliseconds. If a key does not
    ///   receive updates within this duration, it is considered expired. It
    ///   will be skipped by `encode`/`encode_all`, and removed when
    ///   [`remove_outdated`] is called (triggering a `Timeout` event to
    ///   subscribers).
    pub fn new(timeout: i64) -> Self {
        Self {
            inner: Arc::new(EphemeralStoreInner {
                timeout: AtomicI64::new(timeout),
                states: Mutex::new(FxHashMap::default()),
                local_subs: SubscriberSetWithQueue::new(),
                subscribers: SubscriberSetWithQueue::new(),
            }),
        }
    }

    /// Encode the latest value of `key`.
    ///
    /// Expired keys (past timeout) are omitted and produce an empty payload.
    pub fn encode(&self, key: &str) -> Vec<u8> {
        let mut peers_info = Vec::new();
        let now = get_sys_timestamp() as Timestamp;
        let timeout = self
            .inner
            .timeout
            .load(std::sync::atomic::Ordering::Relaxed);
        let states = self.inner.states.lock();
        if let Some(peer_state) = states.get(key) {
            if is_expired(now, peer_state.timestamp, timeout) {
                return vec![];
            }
            peers_info.push(EncodedState {
                key,
                value: peer_state.state.clone(),
                timestamp: peer_state.timestamp,
            });
        }
        postcard::to_allocvec(&peers_info).unwrap()
    }

    /// Encode all non-expired keys.
    ///
    /// Entries that have exceeded the timeout are not included in the payload.
    pub fn encode_all(&self) -> Vec<u8> {
        let now = get_sys_timestamp() as Timestamp;
        let timeout = self
            .inner
            .timeout
            .load(std::sync::atomic::Ordering::Relaxed);
        let states = self.inner.states.lock();
        let peers_info: Vec<_> = states
            .iter()
            .filter(|(_, peer_state)| !is_expired(now, peer_state.timestamp, timeout))
            .map(|(key, peer_state)| EncodedState {
                key,
                value: peer_state.state.clone(),
                timestamp: peer_state.timestamp,
            })
            .collect();
        postcard::to_allocvec(&peers_info).unwrap()
    }

    /// Apply encoded updates imported from another peer/process.
    ///
    /// Subscribers receive an event with `by = Import` and the lists of
    /// `added`/`updated`/`removed` keys as appropriate.
    pub fn apply(&self, data: &[u8]) -> Result<(), Box<str>> {
        let peers_info = match postcard::from_bytes::<Vec<EncodedState>>(data) {
            Ok(ans) => ans,
            Err(err) => return Err(format!("Failed to decode data: {}", err).into()),
        };

        let mut updated_keys = Vec::new();
        let mut added_keys = Vec::new();
        let mut removed_keys = Vec::new();
        let now = get_sys_timestamp() as Timestamp;
        let timeout = self
            .inner
            .timeout
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut states = self.inner.states.lock();
        for EncodedState {
            key,
            value: record,
            timestamp,
        } in peers_info
        {
            if is_expired(now, timestamp, timeout) {
                continue;
            }

            match states.get_mut(key) {
                Some(peer_info) if peer_info.timestamp >= timestamp => {
                    // do nothing
                }
                _ => {
                    let old = states.insert(
                        key.to_string(),
                        State {
                            state: record.clone(),
                            timestamp,
                        },
                    );
                    match (old, record) {
                        (Some(_), Some(_)) => updated_keys.push(key.to_string()),
                        (None, Some(_)) => added_keys.push(key.to_string()),
                        (Some(_), None) => removed_keys.push(key.to_string()),
                        (None, None) => {}
                    }
                }
            }
        }

        drop(states);
        if !self.inner.subscribers.inner().is_empty() {
            self.inner.subscribers.emit(
                &(),
                EphemeralStoreEvent {
                    by: EphemeralEventTrigger::Import,
                    added: Arc::new(added_keys),
                    updated: Arc::new(updated_keys),
                    removed: Arc::new(removed_keys),
                },
            );
        }

        Ok(())
    }

    pub fn set(&self, key: &str, value: impl Into<LoroValue>) {
        self._set_local_state(key, Some(value.into()));
    }

    pub fn delete(&self, key: &str) {
        self._set_local_state(key, None);
    }

    pub fn get(&self, key: &str) -> Option<LoroValue> {
        let states = self.inner.states.lock();
        states.get(key).and_then(|x| x.state.clone())
    }

    /// Remove entries whose last update timestamp has exceeded the timeout.
    ///
    /// If any keys are removed, subscribers receive an event with
    /// `by = Timeout` and the `removed` keys. This does not run automatically
    /// in Rust; call it on your own schedule.
    pub fn remove_outdated(&self) {
        let now = get_sys_timestamp() as Timestamp;
        let timeout = self
            .inner
            .timeout
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut removed = Vec::new();
        let mut states = self.inner.states.lock();
        states.retain(|key, state| {
            if is_expired(now, state.timestamp, timeout) {
                if state.state.is_some() {
                    removed.push(key.clone());
                }
                false
            } else {
                true
            }
        });
        loro_common::shrink_map_if_sparse(&mut states, 64);
        drop(states);
        if !self.inner.subscribers.inner().is_empty() {
            self.inner.subscribers.emit(
                &(),
                EphemeralStoreEvent {
                    by: EphemeralEventTrigger::Timeout,
                    added: Arc::new(Vec::new()),
                    updated: Arc::new(Vec::new()),
                    removed: Arc::new(removed),
                },
            );
        }
    }

    pub fn get_all_states(&self) -> FxHashMap<String, LoroValue> {
        let states = self.inner.states.lock();
        states
            .iter()
            .filter_map(|(k, v)| v.state.as_ref().map(|s| (k.clone(), s.clone())))
            .collect()
    }

    /// Returns `true` if there are no live (non-tombstone) entries stored.
    pub fn is_empty(&self) -> bool {
        !self.inner.states.lock().values().any(|s| s.state.is_some())
    }

    /// Returns `true` if there are any stored entries, including deletion tombstones
    /// waiting to expire.
    pub fn has_entries(&self) -> bool {
        !self.inner.states.lock().is_empty()
    }

    pub fn keys(&self) -> Vec<String> {
        let states = self.inner.states.lock();
        states
            .iter()
            .filter(|(_, v)| v.state.is_some())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Subscribe to local ephemeral/awareness updates.
    ///
    /// The callback receives encoded update bytes whenever local ephemeral state changes.
    /// This is useful for syncing awareness information like cursor positions, selections,
    /// or presence data to other peers in real-time.
    ///
    /// **Auto-unsubscription**: If the callback returns `false`, the subscription will be
    /// automatically removed, providing a convenient way to implement one-time or conditional
    /// subscriptions in Rust.
    ///
    /// # Parameters
    /// - `callback`: Function that receives `&Vec<u8>` (encoded ephemeral updates) and returns `bool`
    ///   - Return `true` to keep the subscription active
    ///   - Return `false` to automatically unsubscribe
    ///
    /// # Example
    /// ```rust
    /// use loro_internal::awareness::EphemeralStore;
    /// use std::sync::{Arc, Mutex};
    ///
    /// let store = EphemeralStore::new(30000);
    /// let update_count = Arc::new(Mutex::new(0));
    /// let count_clone = update_count.clone();
    ///
    /// // Subscribe and collect first 3 updates, then auto-unsubscribe
    /// let sub = store.subscribe_local_updates(Box::new(move |bytes| {
    ///     println!("Received {} bytes of ephemeral data", bytes.len());
    ///     let mut count = count_clone.lock().unwrap();
    ///     *count += 1;
    ///     *count < 3  // Auto-unsubscribe after 3 updates
    /// }));
    ///
    /// store.set("cursor", 42);
    /// ```
    pub fn subscribe_local_updates(&self, callback: LocalEphemeralCallback) -> Subscription {
        self.inner.local_subs.subscribe((), callback)
    }

    pub fn subscribe(&self, callback: EphemeralSubscriber) -> Subscription {
        self.inner.subscribers.subscribe((), callback)
    }

    fn _set_local_state(&self, key: &str, value: Option<LoroValue>) {
        let is_delete = value.is_none();
        let mut states = self.inner.states.lock();
        let old = states.insert(
            key.to_string(),
            State {
                state: value,
                timestamp: get_sys_timestamp() as Timestamp,
            },
        );

        drop(states);
        if !self.inner.local_subs.inner().is_empty() {
            self.inner.local_subs.emit(&(), self.encode(key));
        }
        if !self.inner.subscribers.inner().is_empty() {
            if old.is_some() {
                self.inner.subscribers.emit(
                    &(),
                    EphemeralStoreEvent {
                        by: EphemeralEventTrigger::Local,
                        added: Arc::new(Vec::new()),
                        updated: if !is_delete {
                            Arc::new(vec![key.to_string()])
                        } else {
                            Arc::new(Vec::new())
                        },
                        removed: if !is_delete {
                            Arc::new(Vec::new())
                        } else {
                            Arc::new(vec![key.to_string()])
                        },
                    },
                );
            } else if !is_delete {
                self.inner.subscribers.emit(
                    &(),
                    EphemeralStoreEvent {
                        by: EphemeralEventTrigger::Local,
                        added: Arc::new(vec![key.to_string()]),
                        updated: Arc::new(Vec::new()),
                        removed: Arc::new(Vec::new()),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_expired_saturates_future_timestamps() {
        assert!(!is_expired(100, 200, 10));
        assert!(!is_expired(100, i64::MAX, 10));
        assert!(!is_expired(100, 90, 10));
        assert!(is_expired(101, 90, 10));

        // Future timestamps must not underflow or drop entries in encode / apply / remove_outdated.
        let store = EphemeralStore::new(10);
        let future_ts = (get_sys_timestamp() as Timestamp).saturating_add(60_000);
        let payload = postcard::to_allocvec(&vec![EncodedState {
            key: "future",
            value: Some(LoroValue::from(42)),
            timestamp: future_ts,
        }])
        .unwrap();
        store.apply(&payload).unwrap();
        assert!(!store.is_empty());
        assert!(!store.encode("future").is_empty());
        assert!(!store.encode_all().is_empty());
        store.remove_outdated();
        assert_eq!(store.get("future"), Some(LoroValue::from(42)));
    }

    #[test]
    fn ephemeral_store_is_empty_vs_has_entries_tracks_tombstones_until_removed() {
        let store = EphemeralStore::new(100);
        assert!(store.is_empty());
        assert!(!store.has_entries());

        store.set("k", LoroValue::from(1));
        assert!(!store.is_empty());
        assert!(store.has_entries());

        // Deleting creates a tombstone: is_empty() and get_all_states() report empty,
        // while has_entries() stays true until timeout + remove_outdated clears it.
        store.delete("k");
        assert!(store.is_empty());
        assert!(store.get_all_states().is_empty());
        assert!(
            store.has_entries(),
            "deletion tombstone must keep has_entries() true until expired"
        );

        // Expire the tombstone deterministically without sleeping.
        store.inner.states.lock().get_mut("k").unwrap().timestamp -= 1000;
        store.remove_outdated();
        assert!(!store.has_entries());
        assert!(store.is_empty());
        assert!(store.get_all_states().is_empty());

        // Deleting a non-existent key also creates a tombstone that expires cleanly.
        store.delete("never_existed");
        assert!(store.is_empty());
        assert!(store.has_entries());
        store
            .inner
            .states
            .lock()
            .get_mut("never_existed")
            .unwrap()
            .timestamp -= 1000;
        store.remove_outdated();
        assert!(!store.has_entries());
        assert!(store.is_empty());
    }
}
