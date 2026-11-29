// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use bson::oid::ObjectId;
use dashmap::DashMap;

/// #4657 — a user connection's handle: a delivery puts its message on the
/// connection's queue through it, and the connection's writer sends it
/// ([`super::writer`]).
pub use super::writer::WsSender;

/// Tracks all active WebSocket connections by user ID and connection ID.
/// Each user can have multiple connections (multiple tabs/devices).
pub struct WsStorage {
    /// user_id -> Vec of senders (for user-level broadcasts)
    connections: DashMap<ObjectId, Vec<WsSender>>,
    /// connection_id -> (user_id, sender) for connection-targeted sends
    connection_map: DashMap<String, (ObjectId, WsSender)>,
}

impl WsStorage {
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
            connection_map: DashMap::new(),
        }
    }

    pub fn add(&self, user_id: ObjectId, connection_id: String, sender: WsSender) {
        self.connections
            .entry(user_id)
            .or_default()
            .push(sender.clone());
        self.connection_map.insert(connection_id, (user_id, sender));
    }

    pub fn remove(&self, user_id: &ObjectId, connection_id: &str, sender: &WsSender) {
        if let Some(mut senders) = self.connections.get_mut(user_id) {
            senders.retain(|s| !s.same(sender));
            if senders.is_empty() {
                drop(senders);
                self.connections.remove(user_id);
            }
        }
        self.connection_map.remove(connection_id);
    }

    pub fn get_senders(&self, user_id: &ObjectId) -> Vec<WsSender> {
        self.connections
            .get(user_id)
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Get the sender for a specific connection ID.
    pub fn get_sender_by_connection(&self, connection_id: &str) -> Option<WsSender> {
        self.connection_map
            .get(connection_id)
            .map(|entry| entry.value().1.clone())
    }

    /// Check if a user has any active WebSocket connections.
    pub fn is_connected(&self, user_id: &ObjectId) -> bool {
        self.connections
            .get(user_id)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }

    pub fn all_user_ids(&self) -> Vec<ObjectId> {
        self.connections.iter().map(|r| *r.key()).collect()
    }

    pub fn connection_count(&self) -> usize {
        self.connections.iter().map(|r| r.value().len()).sum()
    }
}

impl Default for WsStorage {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user with two connections: `remove` takes out the one it names, by
    /// its handle, and the user is connected until the last one goes.
    #[test]
    fn remove_takes_out_the_one_connection_it_names() {
        let storage = WsStorage::new();
        let user = ObjectId::new();
        let (one, _one_queue) = WsSender::new();
        let (two, _two_queue) = WsSender::new();
        storage.add(user, "c1".into(), one.clone());
        storage.add(user, "c2".into(), two.clone());

        storage.remove(&user, "c1", &one);

        assert_eq!(storage.connection_count(), 1);
        assert!(storage.get_sender_by_connection("c1").is_none());
        let left = storage.get_senders(&user);
        assert!(left.len() == 1 && left[0].same(&two), "the other one stays");
        assert!(storage.is_connected(&user));

        storage.remove(&user, "c2", &two);

        assert!(!storage.is_connected(&user));
        assert_eq!(storage.connection_count(), 0);
        assert!(storage.all_user_ids().is_empty());
    }
}
