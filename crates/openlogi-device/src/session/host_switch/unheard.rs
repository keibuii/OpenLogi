//! Departures that no listener heard.
//!
//! A host key takes the keyboard away without a report while the key is not
//! diverted: before a session has armed it, and after the keyboard
//! reconnected and dropped the diversion. The press that wakes a sleeping
//! keyboard is of this kind, so no arming is fast enough to hear them all.
//!
//! A keyboard that answered a moment ago and is then gone did not fall
//! asleep. It went to its only other paired slot, or, with several, most
//! likely to the slot of its last heard switch.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use hidpp::{
    device::{Device, DeviceError},
    protocol::v20,
};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info};

use super::{HostSwitchStop, hosts::HostTable};
use crate::{DeviceRoute, SharedChannel};

/// How long after its keys were armed a lost keyboard still counts as one
/// that left on an unheard press. The firmware can drop a diversion in the
/// first seconds after a reconnect, and inventory reports the loss only
/// seconds later. A keyboard that was just used does not fall asleep this
/// soon.
const UNHEARD_WINDOW: Duration = Duration::from_secs(15);
/// How long the keyboard may say nothing to a starting session before it is
/// asked whether it is here. A request to a keyboard that left fails only
/// after 5 s. The ping must not overlap a request that is still being
/// answered: the receiver was seen to stop answering altogether after that.
const START_STALL: Duration = Duration::from_millis(700);
const PRESENCE_TIMEOUT: Duration = Duration::from_millis(500);
const PRESENCE_ATTEMPTS: u32 = 2;
const PRESENCE_RETRY_DELAY: Duration = Duration::from_millis(150);

/// What sessions learned about the keyboards they watched, kept from one
/// session to the next: a keyboard that left can no longer be asked.
#[derive(Clone, Default)]
pub struct HostSwitchMemory(Arc<Mutex<HashMap<DeviceRoute, KnownKeyboard>>>);

#[derive(Default)]
struct KnownKeyboard {
    table: Option<HostTable>,
    /// This computer's slot, once a session armed the keyboard's keys.
    current_host: Option<u8>,
    /// The host of the last switch that a session heard.
    last_destination: Option<u8>,
}

impl HostSwitchMemory {
    pub(super) fn remember(&self, keyboard: &DeviceRoute, table: HostTable) {
        debug!(route = %keyboard, ?table, "keyboard host slots read");
        self.update(keyboard, |known| known.table = Some(table));
    }

    pub(super) fn remember_current_host(&self, keyboard: &DeviceRoute, host: u8) {
        self.update(keyboard, |known| known.current_host = Some(host));
    }

    pub(super) fn current_host(&self, keyboard: &DeviceRoute) -> Option<u8> {
        self.read(keyboard, |known| known.current_host)
    }

    pub(super) fn remember_destination(&self, keyboard: &DeviceRoute, host: u8) {
        self.update(keyboard, |known| known.last_destination = Some(host));
    }

    pub(super) fn table(&self, keyboard: &DeviceRoute) -> Option<HostTable> {
        self.read(keyboard, |known| known.table.clone())
    }

    /// Where the keyboard goes from `current` when nothing reported it: its
    /// only other paired slot, or else the slot of its last heard switch.
    /// A slot can keep a pairing that is no longer used, so more than one
    /// paired slot is common. `None` when neither names a paired slot.
    pub(super) fn likely_destination(&self, keyboard: &DeviceRoute, current: u8) -> Option<u8> {
        self.read(keyboard, |known| {
            let table = known.table.as_ref()?;
            table.only_other_host(current).or_else(|| {
                known
                    .last_destination
                    .filter(|&host| host != current && table.is_paired_slot(host))
            })
        })
    }

    fn update(&self, keyboard: &DeviceRoute, change: impl FnOnce(&mut KnownKeyboard)) {
        let mut keyboards = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        change(keyboards.entry(keyboard.clone()).or_default());
    }

    fn read<T>(
        &self,
        keyboard: &DeviceRoute,
        find: impl FnOnce(&KnownKeyboard) -> Option<T>,
    ) -> Option<T> {
        let keyboards = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        keyboards.get(keyboard).and_then(find)
    }
}

/// Decides whether a keyboard that was lost left for another host unheard.
#[derive(Clone, Copy)]
pub(super) struct UnheardDeparture<'a> {
    pub(super) keyboard: &'a SharedChannel,
    /// This computer's slot on the keyboard.
    pub(super) current_host: u8,
    pub(super) memory: &'a HostSwitchMemory,
}

impl UnheardDeparture<'_> {
    /// The host that the keyboard left for, or `None` when it is still here
    /// or its destination is not known. Only a keyboard whose keys a session
    /// diverted has a known destination.
    pub(super) async fn find(self) -> Option<u8> {
        let host = self
            .memory
            .likely_destination(self.keyboard.route(), self.current_host)?;
        if !self.keyboard_is_gone().await {
            return None;
        }
        info!(route = %self.keyboard.route(), host, "keyboard left before its host keys were armed");
        Some(host)
    }

    /// Drive `step` of a starting session, or return the host that the
    /// keyboard left for meanwhile. The caller keeps `step`, so it can still
    /// finish one that must not be dropped.
    pub(super) async fn interrupts<T>(
        self,
        mut step: Pin<&mut impl Future<Output = T>>,
    ) -> Result<T, u8> {
        let heard = Arc::new(Mutex::new(Instant::now()));
        let _listener = self.keyboard.channel().add_msg_listener_guarded({
            let heard = Arc::clone(&heard);
            let keyboard = self.keyboard.device_index();
            move |message, _| {
                if v20::Message::from(message).header().device_index == keyboard {
                    *heard.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
                }
            }
        });
        let last_heard = || *heard.lock().unwrap_or_else(PoisonError::into_inner);
        let mut asked = Instant::now();
        loop {
            let stalled = last_heard().max(asked) + START_STALL;
            tokio::select! {
                biased;
                done = &mut step => return Ok(done),
                () = sleep_until(stalled) => {}
            }
            if last_heard() + START_STALL > Instant::now() {
                continue;
            }
            if let Some(host) = self.find().await {
                return Err(host);
            }
            asked = Instant::now();
        }
    }

    /// `stop`, or the unheard departure behind it when the keyboard was lost
    /// soon after `armed_at`.
    pub(super) async fn behind(self, stop: HostSwitchStop, armed_at: Instant) -> HostSwitchStop {
        let lost = matches!(
            stop,
            HostSwitchStop::ReceiverSlotGone | HostSwitchStop::ChannelChanged
        );
        if lost && armed_at.elapsed() < UNHEARD_WINDOW {
            self.find().await.map_or(stop, HostSwitchStop::Departed)
        } else {
            stop
        }
    }

    /// Whether the receiver reports that the keyboard is not connected. An
    /// unanswered ping proves nothing: a receiver that is stuck leaves every
    /// request unanswered while the keyboard is still here.
    async fn keyboard_is_gone(self) -> bool {
        for attempt in 1..=PRESENCE_ATTEMPTS {
            let ping = Device::new(
                Arc::clone(self.keyboard.channel()),
                self.keyboard.device_index(),
            );
            match timeout(PRESENCE_TIMEOUT, ping).await {
                Ok(Err(DeviceError::DeviceNotFound)) => {}
                Ok(Ok(_)) => return false,
                Ok(Err(error)) => {
                    debug!(route = %self.keyboard.route(), %error, "keyboard presence unknown");
                    return false;
                }
                Err(_) => {
                    debug!(route = %self.keyboard.route(), "keyboard presence unknown; ping unanswered");
                    return false;
                }
            }
            if attempt < PRESENCE_ATTEMPTS {
                sleep(PRESENCE_RETRY_DELAY).await;
            }
        }
        true
    }
}
