//! Departures that no listener heard.
//!
//! A host key takes the keyboard away without a report while the key is not
//! diverted: before a session has armed it, and after the keyboard
//! reconnected and dropped the diversion. The press that wakes a sleeping
//! keyboard is of this kind, so no arming is fast enough to hear them all.
//!
//! A keyboard that answered a moment ago and is then gone did not fall
//! asleep. When it has exactly one other paired slot, that slot is where it
//! went.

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

/// The slot tables of the keyboards that sessions watched, kept from one
/// session to the next: a keyboard that left can no longer be asked.
#[derive(Clone, Default)]
pub struct HostSwitchMemory(Arc<Mutex<HashMap<DeviceRoute, HostTable>>>);

impl HostSwitchMemory {
    pub(super) fn remember(&self, keyboard: &DeviceRoute, table: HostTable) {
        debug!(route = %keyboard, ?table, "keyboard host slots read");
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(keyboard.clone(), table);
    }

    pub(super) fn table(&self, keyboard: &DeviceRoute) -> Option<HostTable> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(keyboard)
            .cloned()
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
    /// announces its departures, or its destination is not certain.
    pub(super) async fn find(self) -> Option<HostSwitchStop> {
        if self.position.announces {
            return None;
        }
        let host = self
            .memory
            .table(self.keyboard.route())?
            .only_other_host(self.position.current_host)?;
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
