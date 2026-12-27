// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine handle usable from a GUI event loop or tests.
//!
//! [`Engine::spawn`] starts a worker thread that exclusively owns the
//! programmer session and all buffers. Commands are sent with [`Engine::send`]
//! and events are received with [`Engine::try_recv`], [`Engine::recv`] or
//! [`Engine::recv_timeout`] — no UI framework is required.

use crate::command::Command;
use crate::event::Event;
use crate::provider::{EngineConfig, ProgrammerProvider, SystemProvider};
use crate::worker::Worker;
use omniprog_core::control::CancelToken;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Engine {
    tx: Option<Sender<Command>>,
    rx: Receiver<Event>,
    cancel_slot: Arc<Mutex<Option<CancelToken>>>,
    join: Option<JoinHandle<()>>,
}

impl Engine {
    /// Spawn an engine using the default system programmer provider and
    /// bundled chip database.
    pub fn spawn() -> Self {
        Self::spawn_with(SystemProvider, EngineConfig::default())
    }

    /// Spawn an engine with an injected [`ProgrammerProvider`] and config.
    /// Tests use this to supply scripted or wrapped programmers.
    pub fn spawn_with<P: ProgrammerProvider + 'static>(provider: P, config: EngineConfig) -> Self {
        let (tx, rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let cancel_slot = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&cancel_slot);
        let join = thread::Builder::new()
            .name("omniprog-engine".into())
            .spawn(move || {
                let worker = Worker::new(event_tx, Box::new(provider), config, slot);
                worker.run(rx);
            })
            .expect("failed to spawn omniprog-engine worker thread");
        Self {
            tx: Some(tx),
            rx: event_rx,
            cancel_slot,
            join: Some(join),
        }
    }

    /// Queue a command for the worker. Returns false if the worker stopped.
    pub fn send(&self, command: Command) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(command).is_ok())
    }

    /// Non-blocking event poll for GUI event loops.
    pub fn try_recv(&self) -> Option<Event> {
        self.rx.try_recv().ok()
    }

    /// Blocking event receive.
    pub fn recv(&self) -> Option<Event> {
        self.rx.recv().ok()
    }

    /// Wait for the next event with a timeout.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Event> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Drain all currently queued events without blocking.
    pub fn drain_events(&self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Cancel the currently running operation. Safe to call while the worker
    /// is busy executing a long hardware operation.
    pub fn cancel(&self) {
        if let Ok(guard) = self.cancel_slot.lock()
            && let Some(token) = guard.as_ref()
        {
            token.cancel();
        }
        self.send(Command::Cancel);
    }

    /// Stop the worker thread and wait for it to exit.
    pub fn shutdown(mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
