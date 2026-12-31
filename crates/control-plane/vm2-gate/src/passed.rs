//! Passed asks per device for one strike window so a later judge reversal is not a new offence.

use std::collections::VecDeque;

use parking_lot::Mutex;
use vm2_review::jev::strike::local_cooldown::WINDOW_MS;

const MAX_DEVICES: usize = 2000;
const MAX_PER_DEVICE: usize = 32;

type Asks = VecDeque<(String, i64)>;

#[derive(Default)]
pub struct PassedAsks {
    inner: Mutex<VecDeque<(String, Asks)>>,
}

impl PassedAsks {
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

    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}
