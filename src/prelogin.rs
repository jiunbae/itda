//! Room for connections that haven't signed in yet. Anyone who reaches a shared port can open
//! those, so each address gets a few and (on the share port) all of them together a bounded
//! number; a connection leaves this count when it signs in, or ends.
use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
};

pub struct Gate {
    per_peer: usize,
    total: usize,
    waiting: Mutex<Vec<IpAddr>>,
}

/// One connection's place, given back when dropped.
pub struct Place(Arc<Gate>, IpAddr);

impl Gate {
    pub fn new(per_peer: usize, total: usize) -> Arc<Gate> {
        Arc::new(Gate { per_peer, total, waiting: Mutex::new(Vec::new()) })
    }
    /// None: this address, or the port, already has as many as it may.
    pub fn enter(self: &Arc<Gate>, peer: IpAddr) -> Option<Place> {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.len() >= self.total || waiting.iter().filter(|p| **p == peer).count() >= self.per_peer {
            return None;
        }
        waiting.push(peer);
        Some(Place(self.clone(), peer))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut waiting = self.0.waiting.lock().unwrap();
        if let Some(i) = waiting.iter().position(|p| *p == self.1) {
            waiting.swap_remove(i);
        }
    }
}

#[test]
fn one_address_cannot_take_every_place() {
    let (a, b, c) = (IpAddr::from([192, 0, 2, 1]), IpAddr::from([192, 0, 2, 2]), IpAddr::from([192, 0, 2, 3]));
    let gate = Gate::new(2, 3);
    let first = gate.enter(a).unwrap();
    let _second = gate.enter(a).unwrap();
    assert!(gate.enter(a).is_none(), "past the address's own limit");
    let _other = gate.enter(b).unwrap();
    assert!(gate.enter(c).is_none(), "past the port's limit");
    drop(first);
    assert!(gate.enter(c).is_some(), "a place was not given back");
}
