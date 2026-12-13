use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::AlertsConfig;
use crate::metrics::Snapshot;
use crate::telegram::escape_html;

#[derive(Debug, Clone)]
pub struct AlertStateSnapshot {
    pub key: String,
    pub in_alert: bool,
}

#[derive(Debug, Clone)]
pub enum AlertEvent {
    Triggered {
        label: String,
        value: f64,
        threshold: f64,
    },
    Recovered {
        label: String,
        value: f64,
        threshold: f64,
    },
}

#[derive(Debug, Default)]
struct MetricState {
    consecutive_breaches: u32,
    in_alert: bool,
    last_notified: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct AlertEngine {
    states: HashMap<String, MetricState>,
}

impl AlertEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn evaluate(&mut self, snap: &Snapshot, cfg: &AlertsConfig, now: Instant) -> Vec<AlertEvent> {
        let mut events = Vec::new();

        self.check_metric(
            "cpu",
            "CPU",
            snap.cpu_percent,
            cfg.cpu_threshold_percent,
            cfg,
            now,
            &mut events,
        );
        self.check_metric(
            "memory",
            "RAM",
            snap.memory.used_percent(),
            cfg.memory_threshold_percent,
            cfg,
            now,
            &mut events,
        );
        for disk in &snap.disks {
            let key = format!("disk:{}", disk.mount);
            let label = format!("Disk {}", disk.mount);
            self.check_metric(
                &key,
                &label,
                disk.used_percent(),
                cfg.disk_threshold_percent,
                cfg,
                now,
                &mut events,
            );
        }

        events
    }

    pub fn snapshots(&self) -> Vec<AlertStateSnapshot> {
        let mut list: Vec<AlertStateSnapshot> = self
            .states
            .iter()
            .map(|(k, v)| AlertStateSnapshot {
                key: k.clone(),
                in_alert: v.in_alert,
            })
            .collect();
        list.sort_by(|a, b| a.key.cmp(&b.key));
        list
    }

    #[allow(clippy::too_many_arguments)]
    fn check_metric(
        &mut self,
        key: &str,
        label: &str,
        value: f64,
        threshold: f64,
        cfg: &AlertsConfig,
        now: Instant,
        events: &mut Vec<AlertEvent>,
    ) {
        let state = self.states.entry(key.to_string()).or_default();
        let cooldown = Duration::from_secs(cfg.cooldown_secs);
        let recovery_level = (threshold - cfg.recovery_hysteresis_percent).max(0.0);

        if value >= threshold {
            state.consecutive_breaches = state.consecutive_breaches.saturating_add(1);
            let cooldown_elapsed = state
                .last_notified
                .is_none_or(|last| now.duration_since(last) >= cooldown);

            if state.consecutive_breaches >= cfg.consecutive_breaches
                && (!state.in_alert || cooldown_elapsed)
            {
                state.in_alert = true;
                state.last_notified = Some(now);
                events.push(AlertEvent::Triggered {
                    label: label.to_string(),
                    value,
                    threshold,
                });
            }
        } else {
            state.consecutive_breaches = 0;
            if state.in_alert && value <= recovery_level {
                state.in_alert = false;
                state.last_notified = Some(now);
                events.push(AlertEvent::Recovered {
                    label: label.to_string(),
                    value,
                    threshold,
                });
            }
        }
    }
}

pub fn format_alert_event_html(server_name: &str, event: &AlertEvent) -> String {
    match event {
        AlertEvent::Triggered {
            label,
            value,
            threshold,
            ..
        } => format!(
            "🚨 <b>ALERT — {}</b>\n\
             {} tinggi: <code>{:.1}%</code> (threshold <code>{:.0}%</code>)",
            escape_html(server_name),
            escape_html(label),
            value,
            threshold
        ),
        AlertEvent::Recovered {
            label,
            value,
            threshold,
            ..
        } => format!(
            "✅ <b>RECOVERY — {}</b>\n\
             {} kembali normal: <code>{:.1}%</code> (threshold <code>{:.0}%</code>)",
            escape_html(server_name),
            escape_html(label),
            value,
            threshold
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{DiskStats, LoadAverage, MemoryStats};

    fn make_snap(cpu: f64, mem_pct: f64, disk_pct: f64) -> Snapshot {
        Snapshot {
            server_name: "test".into(),
            uptime_secs: 100,
            cpu_percent: cpu,
            load: LoadAverage {
                one: 0.1,
                five: 0.1,
                fifteen: 0.1,
            },
            memory: MemoryStats {
                total_bytes: 1000,
                available_bytes: ((100.0 - mem_pct) * 10.0) as u64,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            },
            disks: vec![DiskStats {
                mount: "/".into(),
                total_bytes: 1000,
                available_bytes: ((100.0 - disk_pct) * 10.0) as u64,
            }],
            net: vec![],
        }
    }

    #[test]
    fn triggers_after_consecutive_breaches_and_recovers_with_hysteresis() {
        let cfg = AlertsConfig {
            cpu_threshold_percent: 80.0,
            memory_threshold_percent: 90.0,
            disk_threshold_percent: 90.0,
            recovery_hysteresis_percent: 5.0,
            cooldown_secs: 60,
            consecutive_breaches: 2,
        };
        let mut engine = AlertEngine::new();
        let t0 = Instant::now();

        // First breach: no alert yet.
        let e1 = engine.evaluate(&make_snap(85.0, 20.0, 20.0), &cfg, t0);
        assert!(e1.is_empty());

        // Second consecutive breach: alert fires.
        let e2 = engine.evaluate(&make_snap(88.0, 20.0, 20.0), &cfg, t0 + Duration::from_secs(10));
        assert_eq!(e2.len(), 1);
        assert!(matches!(e2[0], AlertEvent::Triggered { .. }));

        // Within cooldown: no repeat alert.
        let e3 = engine.evaluate(&make_snap(90.0, 20.0, 20.0), &cfg, t0 + Duration::from_secs(20));
        assert!(e3.is_empty());

        // Drops to 78% (still above 80-5=75% hysteresis): no recovery yet.
        let e4 = engine.evaluate(&make_snap(78.0, 20.0, 20.0), &cfg, t0 + Duration::from_secs(30));
        assert!(e4.is_empty());

        // Drops to 74% (below hysteresis): recovery fires.
        let e5 = engine.evaluate(&make_snap(74.0, 20.0, 20.0), &cfg, t0 + Duration::from_secs(40));
        assert_eq!(e5.len(), 1);
        assert!(matches!(e5[0], AlertEvent::Recovered { .. }));
    }
}
