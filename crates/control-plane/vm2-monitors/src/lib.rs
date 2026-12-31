//! Hard rule: monitors never change/rebind exits, start/stop/recreate containers, or touch deleting slots.

pub mod cron;
pub mod dubias_fingerprint;
pub mod dubias_scorer;
pub mod health_probe;
pub mod js;
pub mod openai_degraded;
pub mod pelican_bicycle;
pub mod test_chat;
pub mod test_schedule;
pub mod warmup;
