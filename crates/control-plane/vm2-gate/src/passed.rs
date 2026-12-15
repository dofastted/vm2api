//! intercept-gate.mjs:61-80 `passedAsks`: human asks the judge passed, per device, for one strike
//! window (a later block of the same ask is the judge changing its mind, not a new offence).

use std::collections::VecDeque;

use parking_lot::Mutex;
use vm2_review::jev::strike::local_cooldown::WINDOW_MS;

const MAX_DEVICES: usize = 2000;
const MAX_PER_DEVICE: usize = 32;

/// One device's remembered asks: `(fingerprint, passed at ms)`, oldest first.
type Asks = VecDeque<(String, i64)>;

/// Insertion-ordered maps (Node `Map` semantics: re-set moves to the end).
#[derive(Default)]
pub struct PassedAsks {
    inner: Mutex<VecDeque<(String, Asks)>>,
}

impl PassedAsks {
    /// `rememberPassedAsk(deviceId, fingerprint, now)`.
    pub fn remember(&self, device_id: &str, fingerprint: &str, now_ms: i64) {
        if device_id.is_empty() || fingerprint.is_empty() {
            return;
        }
        let mut devices = self.inner.lock();
        let mut asks = match devices.iter().position(|(d, _)| d == device_id) {
            Some(i) => devices.remove(i).map(|(_, a)| a).unwrap_or_default(),
            None => VecDeque::new(),
        };
        if let Some(i) = asks.iter().position(|(f, _)| f == fingerprint) {
            asks.remove(i);
        }
        asks.push_back((fingerprint.to_string(), now_ms));
        while asks.len() > MAX_PER_DEVICE {
            asks.pop_front();
        }
        devices.push_back((device_id.to_string(), asks));
        while devices.len() > MAX_DEVICES {
            devices.pop_front();
        }
    }

    /// `askPassedBefore(deviceId, fingerprint, now)`.
    pub fn passed_before(&self, device_id: &str, fingerprint: &str, now_ms: i64) -> bool {
        if fingerprint.is_empty() {
            return false;
        }
        let devices = self.inner.lock();
        devices
            .iter()
            .find(|(d, _)| d == device_id)
            .and_then(|(_, asks)| asks.iter().find(|(f, _)| f == fingerprint))
            .is_some_and(|(_, at)| now_ms - at <= WINDOW_MS)
    }

    /// `resetPassedAsks()` (tests).
    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}
