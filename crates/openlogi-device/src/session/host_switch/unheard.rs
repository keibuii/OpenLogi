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
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use hidpp::device::Device;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info};

use super::{HostSwitchStop, KeyboardPosition, hosts::HostTable};
use crate::{DeviceRoute, SharedChannel};

/// How long after its keys were armed a lost keyboard still counts as one
/// that left on a press made before that. Inventory needs about a second to
/// report the loss.
const UNHEARD_WINDOW: Duration = Duration::from_secs(3);
/// How long arming may stall before the keyboard is asked whether it is here.
pub(super) const ARM_STALL: Duration = Duration::from_millis(700);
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
    /// The host of the last switch that a session heard.
    last_destination: Option<u8>,
}

impl HostSwitchMemory {
    pub(super) fn remember(&self, keyboard: &DeviceRoute, table: HostTable) {
        debug!(route = %keyboard, ?table, "keyboard host slots read");
        self.update(keyboard, |known| known.table = Some(table));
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
    pub(super) position: KeyboardPosition,
    pub(super) memory: &'a HostSwitchMemory,
}

impl UnheardDeparture<'_> {
    /// The departure of the keyboard, or `None` when it is still here, it
    /// announces its departures, or its destination is not known.
    pub(super) async fn find(self) -> Option<HostSwitchStop> {
        if self.position.announces {
            return None;
        }
        let host = self
            .memory
            .likely_destination(self.keyboard.route(), self.position.current_host)?;
        if self.keyboard_answers().await {
            return None;
        }
        info!(route = %self.keyboard.route(), host, "keyboard left before its host keys were armed");
        Some(HostSwitchStop::Departed(host))
    }

    /// `stop`, or the unheard departure behind it when the keyboard was lost
    /// soon after `armed_at`.
    pub(super) async fn behind(self, stop: HostSwitchStop, armed_at: Instant) -> HostSwitchStop {
        let lost = matches!(
            stop,
            HostSwitchStop::ReceiverSlotGone | HostSwitchStop::ChannelChanged
        );
        if lost && armed_at.elapsed() < UNHEARD_WINDOW {
            self.find().await.unwrap_or(stop)
        } else {
            stop
        }
    }

    async fn keyboard_answers(self) -> bool {
        for attempt in 1..=PRESENCE_ATTEMPTS {
            let ping = Device::new(
                Arc::clone(self.keyboard.channel()),
                self.keyboard.device_index(),
            );
            if matches!(timeout(PRESENCE_TIMEOUT, ping).await, Ok(Ok(_))) {
                return true;
            }
            if attempt < PRESENCE_ATTEMPTS {
                sleep(PRESENCE_RETRY_DELAY).await;
            }
        }
        false
    }
}
