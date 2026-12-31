//! Admission shared by discovery and game-port LAN signaling.
//! Only pending negotiations are counted, never established game sessions.
use super::ConnectionKey;
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use webrtc::peer_connection::RTCIceCandidateInit;

type Candidate = RTCIceCandidateInit;
const MAX_PENDING: usize = 256;
const PER_ADDRESS: usize = 16;
const WINDOW: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    pending: HashMap<ConnectionKey, (IpAddr, mpsc::Sender<Candidate>)>,
    starts: VecDeque<(Instant, IpAddr)>,
}

#[derive(Default, Clone)]
pub(super) struct Admissions(Arc<Mutex<State>>);

pub(super) struct Reservation {
    owner: Admissions,
    key: ConnectionKey,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.owner
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .remove(&self.key);
    }
}

impl Admissions {
    pub(super) fn reserve(
        &self,
        key: ConnectionKey,
        ip: IpAddr,
        now: Instant,
    ) -> Option<(Reservation, mpsc::Receiver<Candidate>)> {
        let ip = ip.to_canonical();
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        while state
            .starts
            .front()
            .is_some_and(|(start, _)| now.saturating_duration_since(*start) >= WINDOW)
        {
            state.starts.pop_front();
        }
        // Only accepted requests consume space. Retransmissions cannot replace
        // a live candidate queue, and early failures still count as starts.
        if state.pending.contains_key(&key)
            || state.pending.len() >= MAX_PENDING
            || state.starts.len() >= MAX_PENDING
            || state
                .pending
                .values()
                .filter(|(peer, _)| *peer == ip)
                .count()
                >= PER_ADDRESS
            || state.starts.iter().filter(|(_, peer)| *peer == ip).count() >= PER_ADDRESS
        {
            return None;
        }
        let (tx, rx) = mpsc::channel(64);
        state.pending.insert(key, (ip, tx));
        state.starts.push_back((now, ip));
        Some((
            Reservation {
                owner: self.clone(),
                key,
            },
            rx,
        ))
    }

    pub(super) fn candidates(
        &self,
        key: ConnectionKey,
        ip: IpAddr,
    ) -> Option<mpsc::Sender<Candidate>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .get(&key)
            .filter(|(peer, _)| *peer == ip.to_canonical())
            .map(|(_, tx)| tx.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{Admissions, Instant, IpAddr, MAX_PENDING, PER_ADDRESS, WINDOW};
    use std::net::Ipv4Addr;

    #[test]
    fn retransmission_preserves_the_original_candidate_queue() {
        let table = Admissions::default();
        let ip = Ipv4Addr::LOCALHOST;
        let remote = IpAddr::from([192, 0, 2, 3]);
        let now = Instant::now();
        let key = (3, 9);
        let attempt = table.reserve(key, ip.into(), now);
        assert!(attempt.is_some());
        assert!(table.clone().reserve(key, ip.into(), now).is_none());
        assert!(table.candidates(key, ip.to_ipv6_mapped().into()).is_some());
        assert!(table.candidates(key, remote).is_none());
        drop(attempt);
        assert!(table.candidates(key, ip.into()).is_none());
        assert!(table.reserve(key, ip.into(), now).is_some());
    }

    #[test]
    fn cancelled_negotiations_release_capacity_without_resetting_the_rate() {
        let table = Admissions::default();
        let now = Instant::now();
        let ip = IpAddr::from(Ipv4Addr::LOCALHOST);
        for id in 0..PER_ADDRESS {
            assert!(table.reserve((1, id as u64), ip, now).is_some());
        }
        assert!(table.reserve((1, 0), ip, now).is_none());
        assert!(table.reserve((2, 0), [192, 0, 2, 1].into(), now).is_some());
        assert!(table.reserve((1, 0), ip, now + WINDOW).is_some());
    }

    #[test]
    fn pending_limit_is_shared_across_listeners_and_survives_window_expiry() {
        let first = Admissions::default();
        let second = first.clone();
        let now = Instant::now();
        let mut leases: Vec<_> = (0..MAX_PENDING)
            .filter_map(|id| {
                let addr = Ipv4Addr::from(0xc000_0200 + id as u32);
                first.reserve((1, id as u64), addr.into(), now)
            })
            .collect();
        assert_eq!(leases.len(), MAX_PENDING);
        let ip = IpAddr::from(Ipv4Addr::LOCALHOST);
        assert!(second.reserve((2, 0), ip, now + WINDOW).is_none());
        leases.pop();
        assert!(second.reserve((2, 0), ip, now + WINDOW).is_some());
    }
}
