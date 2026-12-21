//! The shell owns the published revision and autostart state. Only the controller
//! supplies full replacements for the remaining fields.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard};

use crate::status::{AutostartState, UiSnapshot};

pub(crate) struct SnapshotStore {
    latest: RwLock<UiSnapshot>,
    refresh_generation: AtomicU64,
}

impl SnapshotStore {
    pub(crate) fn new(initial: UiSnapshot) -> Self {
        Self {
            latest: RwLock::new(initial),
            refresh_generation: AtomicU64::new(0),
        }
    }

    pub(crate) fn latest(&self) -> RwLockReadGuard<'_, UiSnapshot> {
        self.latest.read().unwrap()
    }

    /// Assign the revision in storage order and return an owned snapshot for delivery.
    fn commit(latest: &mut UiSnapshot) -> UiSnapshot {
        latest.revision += 1;
        latest.clone()
    }

    pub(crate) fn controller(&self, mut snapshot: UiSnapshot) -> UiSnapshot {
        let mut latest = self.latest.write().unwrap();
        snapshot.revision = latest.revision;
        snapshot.autostart = latest.autostart.clone();
        *latest = snapshot;
        Self::commit(&mut latest)
    }

    pub(crate) fn refresh_autostart(
        &self,
        read: impl FnOnce() -> AutostartState,
    ) -> Option<UiSnapshot> {
        // The plugin can block or re-enter. Even an unchanged observation on
        // refocus supersedes an earlier read, independent of controller revisions.
        let generation = self.refresh_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let autostart = read();
        let mut latest = self.latest.write().unwrap();
        if self.refresh_generation.load(Ordering::SeqCst) != generation
            || latest.autostart == autostart
        {
            return None;
        }
        latest.autostart = autostart;
        Some(Self::commit(&mut latest))
    }

    pub(crate) fn controller_stopped(&self) -> UiSnapshot {
        let mut latest = self.latest.write().unwrap();
        let status = &mut latest.status;
        status.state = "disconnected";
        status.level = "error";
        status.phase = "failed";
        status.message = Some("内部エラーが発生したため終了します".into());
        status.detail = Some("controller stopped".into());
        Self::commit(&mut latest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::SettingsCoordinator;
    use crate::status::UiStatus;

    const ENABLED: AutostartState = AutostartState {
        enabled: true,
        available: true,
    };

    fn initial() -> UiSnapshot {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "models_dir = {:?}\n[asr]\nmodel = \"haas\"\n",
                temp.path().join("models")
            ),
        )
        .unwrap();
        let settings = SettingsCoordinator::load(path, crate::cli::capabilities())
            .unwrap()
            .snapshot();
        UiSnapshot {
            revision: 0,
            status: UiStatus {
                state: "idle",
                level: "ok",
                phase: "ready",
                message: None,
                detail: None,
                hotkey: settings.hotkey.clone(),
                local_punct: settings.local_punct,
                strip_trailing_period: settings.strip_trailing_period,
            },
            settings,
            autostart: AutostartState {
                enabled: false,
                available: true,
            },
            onboarding: None,
            history: vec![crate::history::HistoryEntry {
                id: 1,
                at: chrono::DateTime::UNIX_EPOCH,
                raw: "test".into(),
                text: "test".into(),
            }],
            bootstrap_error: None,
        }
    }

    #[test]
    fn idle_refocus_publishes_only_external_changes() {
        let mut expected = initial();
        let store = SnapshotStore::new(expected.clone());
        expected.autostart.enabled = true;
        expected.revision = 1;
        assert_eq!(store.refresh_autostart(|| ENABLED).unwrap(), expected);
        assert!(store.refresh_autostart(|| ENABLED).is_none());
        assert_eq!(*store.latest(), expected);
    }

    #[test]
    fn delayed_toggle_cannot_undo_a_newer_external_read() {
        let mut cleared = initial();
        let store = SnapshotStore::new(cleared.clone());
        cleared.history.clear();
        let delayed = store.refresh_autostart(|| {
            store.controller(cleared.clone());
            // The OS switched back before refocus. This observation still
            // supersedes the toggle even though it needs no new revision.
            assert!(store
                .refresh_autostart(|| cleared.autostart.clone())
                .is_none());
            ENABLED
        });
        assert!(delayed.is_none());
        cleared.revision = 1;
        assert_eq!(*store.latest(), cleared);
    }

    #[test]
    fn delayed_external_read_cannot_undo_a_newer_toggle() {
        let store = SnapshotStore::new(initial());
        let delayed = store.refresh_autostart(|| {
            let stale = store.latest().autostart.clone();
            let toggle = store.refresh_autostart(|| ENABLED).unwrap();
            assert_eq!(toggle.revision, 1);
            stale
        });
        assert!(delayed.is_none());
        assert_eq!(store.latest().autostart, ENABLED);
        assert_eq!(store.latest().revision, 1);
    }

    #[test]
    fn autostart_finishing_after_clear_keeps_the_cleared_snapshot() {
        let mut cleared = initial();
        let store = SnapshotStore::new(cleared.clone());
        cleared.history.clear();
        cleared.status.state = "recording";
        cleared.settings.transcript_log = true;

        let committed = store
            .refresh_autostart(|| {
                let published = store.controller(cleared.clone());
                assert_eq!(published.revision, 1);
                ENABLED
            })
            .unwrap();

        cleared.revision = 2;
        cleared.autostart.enabled = true;
        assert_eq!(committed, cleared);
        assert_eq!(*store.latest(), committed);
    }

    #[test]
    fn controller_publish_preserves_shell_autostart_without_querying_the_plugin() {
        let mut controller = initial();
        let store = SnapshotStore::new(controller.clone());
        controller.history.clear();
        controller.autostart.available = false;
        controller.revision = 99;
        store.refresh_autostart(|| ENABLED).unwrap();
        let published = store.controller(controller);

        assert_eq!(published.revision, 2);
        assert_eq!(published.autostart, ENABLED);
        assert!(published.history.is_empty());
        assert_eq!(*store.latest(), published);
    }

    #[test]
    fn controller_death_and_autostart_only_patch_their_own_fields() {
        let mut cleared = initial();
        let store = SnapshotStore::new(cleared.clone());
        let disabled = cleared.autostart.clone();
        cleared.history.clear();
        store.controller(cleared);
        store.refresh_autostart(|| ENABLED).unwrap();
        let failed = store.controller_stopped();
        assert_eq!(failed.revision, 3);
        assert_eq!(failed.autostart, ENABLED);
        assert!(failed.history.is_empty());
        assert_eq!(failed.status.phase, "failed");

        let disabled = store.refresh_autostart(|| disabled).unwrap();
        assert_eq!(disabled.revision, 4);
        assert_eq!(disabled.status, failed.status);
        assert!(!disabled.autostart.enabled);
        assert!(disabled.history.is_empty());
        assert_eq!(*store.latest(), disabled);
    }
}
