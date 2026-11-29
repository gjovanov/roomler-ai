// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use axum::extract::ws::{Message, Utf8Bytes};
use bson::oid::ObjectId;
use std::sync::Arc;
use tracing::trace;

use super::redis_pubsub::RedisPubSub;
use super::storage::WsStorage;
use super::writer::Queued;

/// Broadcasts a JSON message to all connections of the specified users.
pub async fn broadcast(ws_storage: &WsStorage, user_ids: &[ObjectId], message: &serde_json::Value) {
    let text = Utf8Bytes::from(serde_json::to_string(message).unwrap_or_default());

    for user_id in user_ids {
        let senders = ws_storage.get_senders(user_id);
        for sender in senders {
            match sender.deliver(Message::Text(text.clone())).await {
                // #4402 — TRACE: one line per connection per message, with
                // no type.
                Queued::Yes => trace!(?user_id, "WS message queued"),
                ended => trace!(
                    ?user_id,
                    ?ended,
                    "WS message not queued: the connection ends"
                ),
            }
        }
    }
}

/// Sends a JSON message to a specific user's connections.
pub async fn send_to_user(ws_storage: &WsStorage, user_id: &ObjectId, message: &serde_json::Value) {
    broadcast(ws_storage, &[*user_id], message).await;
}

/// Broadcasts a JSON message locally AND publishes to Redis for cross-instance delivery.
/// Use this for events that must reach users on any server instance (e.g., message:create,
/// typing, presence, reactions, call events).
pub async fn broadcast_with_redis(
    ws_storage: &WsStorage,
    redis_pubsub: &Option<Arc<RedisPubSub>>,
    user_ids: &[ObjectId],
    message: &serde_json::Value,
) {
    // Local broadcast (same instance)
    broadcast(ws_storage, user_ids, message).await;

    // Cross-instance broadcast via Redis Pub/Sub. `origin` lets the
    // subscriber loop drop envelopes this instance published itself —
    // local delivery already happened above, so without the guard every
    // event double-delivers on its origin pod.
    if let Some(pubsub) = redis_pubsub {
        let envelope = serde_json::json!({
            "origin": pubsub.instance_id(),
            "user_ids": user_ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>(),
            "message": message,
        });
        if let Err(e) = pubsub.publish(&envelope.to_string()).await {
            tracing::error!("Failed to publish to Redis Pub/Sub: {}", e);
        }
    }
}

/// S6 — broadcast to EVERY connected user on EVERY instance.
///
/// `broadcast_with_redis` ships an explicit recipient list computed by
/// the publisher; for presence fan-out that list was the PUBLISHING
/// pod's `all_user_ids()`, so users whose sockets live on the other pod
/// never heard about it. This variant marks the envelope
/// `"broadcast": true` — each subscriber delivers to its OWN local
/// user set instead of the origin's snapshot.
pub async fn broadcast_all_with_redis(
    ws_storage: &WsStorage,
    redis_pubsub: &Option<Arc<RedisPubSub>>,
    message: &serde_json::Value,
) {
    let local_users = ws_storage.all_user_ids();
    broadcast(ws_storage, &local_users, message).await;

    if let Some(pubsub) = redis_pubsub {
        let envelope = serde_json::json!({
            "origin": pubsub.instance_id(),
            "broadcast": true,
            "message": message,
        });
        if let Err(e) = pubsub.publish(&envelope.to_string()).await {
            tracing::error!("Failed to publish broadcast to Redis Pub/Sub: {}", e);
        }
    }
}

/// Sends a JSON message to a specific user locally AND via Redis for cross-instance delivery.
pub async fn send_to_user_with_redis(
    ws_storage: &WsStorage,
    redis_pubsub: &Option<Arc<RedisPubSub>>,
    user_id: &ObjectId,
    message: &serde_json::Value,
) {
    broadcast_with_redis(ws_storage, redis_pubsub, &[*user_id], message).await;
}

/// Sends a JSON message to a specific connection by connection_id.
/// Used for media signaling responses that should target a single tab/device.
pub async fn send_to_connection(
    ws_storage: &WsStorage,
    connection_id: &str,
    message: &serde_json::Value,
) {
    if let Some(sender) = ws_storage.get_sender_by_connection(connection_id) {
        let text = serde_json::to_string(message).unwrap_or_default();
        match sender.deliver(Message::text(text)).await {
            Queued::Yes => {}
            ended => trace!(%connection_id, ?ended, "WS message not queued: the connection ends"),
        }
    }
}

/// C-4 — cluster-aware single-connection delivery: local socket when
/// present, else a **conn-addressed** envelope on the global channel
/// (connection UUIDs are globally unique, so no per-conn directory is
/// needed — the pod holding the socket delivers, everyone else drops).
/// This is how a media-room owner reaches participants whose WS lives
/// on another pod.
pub async fn send_to_connection_routed(
    ws_storage: &WsStorage,
    redis_pubsub: &Option<Arc<RedisPubSub>>,
    connection_id: &str,
    message: &serde_json::Value,
) {
    if ws_storage.get_sender_by_connection(connection_id).is_some() {
        send_to_connection(ws_storage, connection_id, message).await;
        return;
    }
    if let Some(pubsub) = redis_pubsub {
        let envelope = serde_json::json!({
            "origin": pubsub.instance_id(),
            "conn": connection_id,
            "message": message,
        });
        if let Err(e) = pubsub.publish(&envelope.to_string()).await {
            tracing::error!("Failed to publish conn-addressed WS message: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::writer::{Queue, USER_SOCKET_QUEUE_BYTES, WsSender};
    use futures::FutureExt;

    /// A connection of `user` named `id`, and its queue, which no writer
    /// reads.
    fn connect(storage: &WsStorage, user: ObjectId, id: &str) -> Queue {
        let (sender, queue) = WsSender::new();
        storage.add(user, id.to_string(), sender);
        queue
    }

    /// A connection of `user` named `id` whose queue is full: its one slot
    /// is taken and no writer reads it.
    fn connect_full(storage: &WsStorage, user: ObjectId, id: &str) -> (WsSender, Queue) {
        let (sender, queue) = WsSender::with_limits(1, USER_SOCKET_QUEUE_BYTES);
        assert_eq!(sender.send(Message::text("first")), Queued::Yes);
        storage.add(user, id.to_string(), sender.clone());
        (sender, queue)
    }

    /// The text of the next message on `queue`.
    fn next_text(queue: &mut Queue) -> Option<String> {
        match queue.try_recv()? {
            Message::Text(text) => Some(text.as_str().to_owned()),
            other => panic!("not a text frame: {other:?}"),
        }
    }

    /// A broadcast to three users' connections, one of them full: the
    /// broadcast returns on its first poll, every other connection's queue
    /// holds the message, and the full one has ended.
    #[test]
    fn a_broadcast_queues_and_returns_at_once() {
        let storage = WsStorage::new();
        let (a, b, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let mut queues = vec![
            connect(&storage, a, "a1"),
            connect(&storage, a, "a2"),
            connect(&storage, b, "b1"),
            connect(&storage, c, "c1"),
        ];
        let (full, _full_queue) = connect_full(&storage, b, "b2");
        let message = serde_json::json!({ "type": "message:create", "n": 1 });

        assert!(
            broadcast(&storage, &[a, b, c], &message)
                .now_or_never()
                .is_some(),
            "the broadcast returns at once"
        );

        for queue in &mut queues {
            assert_eq!(next_text(queue), Some(message.to_string()));
        }
        assert_eq!(
            full.send(Message::text("later")),
            Queued::Ended,
            "the connection whose queue was full has ended"
        );
    }

    /// `send_to_connection` returns on its first poll, whether the
    /// connection's queue has room or is full; the message is on the first
    /// one's queue, and the full one has ended.
    #[test]
    fn send_to_connection_returns_at_once() {
        let storage = WsStorage::new();
        let user = ObjectId::new();
        let mut queue = connect(&storage, user, "c1");
        let (full, _full_queue) = connect_full(&storage, user, "c2");
        let message = serde_json::json!({ "type": "media:new_producer", "n": 2 });

        for id in ["c1", "c2", "c3"] {
            assert!(
                send_to_connection(&storage, id, &message)
                    .now_or_never()
                    .is_some(),
                "a send to {id} returns at once"
            );
        }
        assert!(
            send_to_connection_routed(&storage, &None, "c1", &message)
                .now_or_never()
                .is_some(),
            "a routed send to a local connection returns at once"
        );

        assert_eq!(next_text(&mut queue), Some(message.to_string()));
        assert_eq!(next_text(&mut queue), Some(message.to_string()));
        assert_eq!(full.send(Message::text("later")), Queued::Ended);
    }
}
