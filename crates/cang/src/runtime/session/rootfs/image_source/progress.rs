use std::collections::HashMap;
use std::sync::Mutex;

use kiri_image::Progress;

pub(crate) type SyncProgressFn<'a> = dyn Fn(SyncProgress) + Sync + 'a;

pub(crate) enum SyncProgress {
    Pull(Progress),
    Stage(String),
}

pub(crate) struct SyncProgressReporter {
    state: Mutex<PullProgressState>,
}

impl SyncProgressReporter {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(PullProgressState::default()),
        }
    }

    pub(crate) fn report(&self, event: SyncProgress) {
        if let SyncProgress::Stage(message) = event {
            eprintln!("sync: {message}");
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        for line in state.format_pull(event) {
            eprintln!("{line}");
        }
    }
}

#[derive(Default)]
struct PullProgressState {
    layers: usize,
    done: usize,
    total_bytes: u64,
    cached_bytes: u64,
    layer_steps: HashMap<String, u8>,
    seen_got: HashMap<String, u64>,
}

impl PullProgressState {
    fn format_pull(&mut self, event: SyncProgress) -> Vec<String> {
        let SyncProgress::Pull(progress) = event else {
            return Vec::new();
        };
        match progress {
            Progress::Resolved {
                layers,
                bytes,
                cached,
            } => {
                self.layers = layers;
                self.total_bytes = bytes;
                vec![format!(
                    "pull: resolved {layers} layers ({} total, {cached} cached)",
                    human_bytes(bytes)
                )]
            }
            Progress::Layer {
                digest: _,
                size,
                cached,
            } => {
                if cached {
                    self.cached_bytes = self.cached_bytes.saturating_add(size);
                }
                Vec::new()
            }
            Progress::Downloading { digest, got, size } => {
                let short = short_digest(&digest).to_owned();
                self.seen_got.insert(digest.clone(), got);
                let step = got.saturating_mul(4).checked_div(size).unwrap_or(0).min(3) as u8;
                let entry = self.layer_steps.entry(digest).or_insert(0);
                if step == 0 || *entry >= step {
                    return Vec::new();
                }
                *entry = step;
                vec![format!(
                    "pull: {}/{} fetched | layer {} {}% | {}/{} done",
                    human_bytes(self.overall_got()),
                    human_bytes(self.total_bytes.saturating_sub(self.cached_bytes)),
                    short,
                    step * 25,
                    self.done,
                    self.layers
                )]
            }
            Progress::LayerDone {
                digest,
                bytes,
                cached,
            } => {
                self.done += 1;
                self.seen_got
                    .insert(digest.clone(), if cached { 0 } else { bytes });
                let detail = if cached {
                    "cached".to_owned()
                } else {
                    format!("fetched {}", human_bytes(bytes))
                };
                let mut lines = vec![format!(
                    "pull: layer {} {} | {}/{} done",
                    short_digest(&digest),
                    detail,
                    self.done,
                    self.layers
                )];
                if self.layers > 0 && self.done == self.layers {
                    lines.push("pull: verifying layer checksums".to_owned());
                }
                lines
            }
            Progress::MirrorFallback { mirror, reason } => vec![format!(
                "pull: mirror {mirror} failed ({reason}); trying next source"
            )],
            Progress::FromMirror { mirror } => {
                vec![format!("pull: fetching layers from mirror {mirror}")]
            }
        }
    }

    fn overall_got(&self) -> u64 {
        self.seen_got.values().copied().sum()
    }
}

fn short_digest(digest: &str) -> &str {
    digest.get(..19).unwrap_or(digest)
}

fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * KIB;
    const GIB: f64 = 1024.0 * MIB;
    if (bytes as f64) >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else if (bytes as f64) >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_progress_throttles_to_quarter_steps() {
        let mut state = PullProgressState::default();
        let line = state.format_pull(SyncProgress::Pull(Progress::Resolved {
            layers: 2,
            bytes: 300 * 1024 * 1024,
            cached: 1,
        }));
        assert_eq!(
            line,
            vec!["pull: resolved 2 layers (300.0 MiB total, 1 cached)".to_owned()]
        );
        state.format_pull(SyncProgress::Pull(Progress::Layer {
            digest: "sha256:aaaaaaaaaaaa1111".to_owned(),
            size: 200 * 1024 * 1024,
            cached: false,
        }));
        state.format_pull(SyncProgress::Pull(Progress::Layer {
            digest: "sha256:bbbbbbbbbbbb2222".to_owned(),
            size: 100 * 1024 * 1024,
            cached: true,
        }));

        let line = state.format_pull(SyncProgress::Pull(Progress::Downloading {
            digest: "sha256:aaaaaaaaaaaa1111".to_owned(),
            got: 50 * 1024 * 1024,
            size: 200 * 1024 * 1024,
        }));
        assert_eq!(
            line,
            vec![
                "pull: 50.0 MiB/200.0 MiB fetched | layer sha256:aaaaaaaaaaaa 25% | 0/2 done"
                    .to_owned()
            ]
        );

        for got in [60, 70, 99] {
            assert!(
                state
                    .format_pull(SyncProgress::Pull(Progress::Downloading {
                        digest: "sha256:aaaaaaaaaaaa1111".to_owned(),
                        got: got * 1024 * 1024,
                        size: 200 * 1024 * 1024,
                    }))
                    .is_empty()
            );
        }
        assert!(
            !state
                .format_pull(SyncProgress::Pull(Progress::Downloading {
                    digest: "sha256:aaaaaaaaaaaa1111".to_owned(),
                    got: 110 * 1024 * 1024,
                    size: 200 * 1024 * 1024,
                }))
                .is_empty()
        );
    }

    #[test]
    fn reporter_handles_parallel_kiri_callbacks() {
        let reporter = std::sync::Arc::new(SyncProgressReporter::new());
        reporter.report(SyncProgress::Stage("pulling".to_owned()));
        reporter.report(SyncProgress::Pull(Progress::Resolved {
            layers: 4,
            bytes: 400,
            cached: 0,
        }));
        std::thread::scope(|scope| {
            for layer in 0..4 {
                let reporter = std::sync::Arc::clone(&reporter);
                scope.spawn(move || {
                    let digest = format!("sha256:layer{layer}");
                    reporter.report(SyncProgress::Pull(Progress::Downloading {
                        digest: digest.clone(),
                        got: 200,
                        size: 400,
                    }));
                    reporter.report(SyncProgress::Pull(Progress::LayerDone {
                        digest,
                        bytes: 400,
                        cached: false,
                    }));
                });
            }
        });
        assert_eq!(reporter.state.lock().unwrap().done, 4);
    }

    #[test]
    fn layer_done_and_mirror_events_render_progress_lines() {
        let mut state = PullProgressState {
            layers: 2,
            ..Default::default()
        };
        assert_eq!(
            state.format_pull(SyncProgress::Pull(Progress::LayerDone {
                digest: "sha256:bbbbbbbbbbbb2222".to_owned(),
                bytes: 100 * 1024 * 1024,
                cached: true,
            })),
            vec!["pull: layer sha256:bbbbbbbbbbbb cached | 1/2 done".to_owned()]
        );
        assert_eq!(
            state.format_pull(SyncProgress::Pull(Progress::LayerDone {
                digest: "sha256:cccccccccccc3333".to_owned(),
                bytes: 100 * 1024 * 1024,
                cached: false,
            })),
            vec![
                "pull: layer sha256:cccccccccccc fetched 100.0 MiB | 2/2 done".to_owned(),
                "pull: verifying layer checksums".to_owned(),
            ]
        );
        assert_eq!(
            state.format_pull(SyncProgress::Pull(Progress::MirrorFallback {
                mirror: "mirror.example".to_owned(),
                reason: "timeout".to_owned(),
            })),
            vec!["pull: mirror mirror.example failed (timeout); trying next source".to_owned()]
        );
    }
}
