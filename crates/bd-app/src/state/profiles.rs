//! Windows local folder selection is per account. The optional final setup
//! screen and the permanent Overview action share the exact same flow.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bd_ffi::known_folders::{Folder, MoveState, Record};
use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;

use crate::host::{TaskProgress, TaskProgressSnapshot};
use crate::profile_import::{Availability, ImportMode, Job, MoveReport, Outcome, Preview, Request, Response, Row};

use super::{AppState, FolderList, Status};

#[derive(Default)]
pub(crate) enum Step {
    #[default]
    Closed,
    Open,
    Inactive,
    Choose,
    Review(Preview),
    Restore(Record),
    Resume(Record),
    FinishBackup(Record),
    UseOriginal(Record),
    Forget(Record),
    Imported(Vec<Outcome>),
    Restored(Option<std::path::PathBuf>),
    UsedOriginal,
    Failed(String),
}

pub(crate) struct Running {
    pub label: String,
    pub progress: TaskProgress,
    pub cancel: AtomicBool,
}

#[derive(Default)]
pub(crate) struct ProfileState {
    pub step: Step,
    /// Only determines whether the account should offer local recovery after
    /// auth expires. All actions check the live journal again in the worker.
    pub recovery: bool,
    pub onboarding: bool,
    pub rows: Vec<Row>,
    pub incomplete: Vec<std::path::PathBuf>,
    pub selected: Vec<Folder>,
    pub running: Option<Arc<Running>>,
    pub moves: MoveTracker,
}

#[derive(Default)]
pub(crate) struct MoveTracker {
    scheduled: bool,
    cancel: Option<Arc<AtomicBool>>,
    activity: Option<Arc<MoveActivity>>,
    pub reports: Vec<MoveReport>,
}

#[derive(Default)]
struct MoveActivity {
    network: bd_ffi::known_folders::online::CancelToken,
    folder: Mutex<Option<Folder>>,
    progress: TaskProgress,
}

impl MoveTracker {
    pub fn progress(&self, folder: Folder) -> Option<TaskProgressSnapshot> {
        let activity = self.activity.as_ref()?;
        (*activity.folder.lock().ok()? == Some(folder)).then(|| activity.progress.snapshot())
    }

    pub(super) fn interrupt(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
        }
        if let Some(activity) = &self.activity {
            activity.network.cancel();
        }
    }
}

impl Drop for MoveTracker {
    fn drop(&mut self) {
        self.interrupt();
    }
}

impl ProfileState {
    fn apply_reports(&mut self, reports: Vec<MoveReport>) -> bool {
        let more = reports.iter().any(|r| r.record.movement.pending());
        for report in reports {
            let record = &report.record;
            for row in &mut self.rows {
                if let Availability::Imported(current) | Availability::Moving(current) = &mut row.availability {
                    if current.folder == record.folder && current.remote_id == record.remote_id {
                        current.movement = record.movement.clone();
                        if matches!(record.movement, MoveState::Complete { .. }) {
                            row.path = Some(record.target.clone());
                            row.availability = Availability::Imported(record.clone());
                        }
                    }
                }
            }
            self.moves.reports.retain(|r| r.record.folder != record.folder);
            self.moves.reports.push(report);
        }
        more
    }

    fn open(onboarding: bool) -> Self {
        Self {
            step: Step::Open,
            onboarding,
            ..Default::default()
        }
    }

    fn navigate(&mut self, next: Step) {
        if self.running.is_some() {
            return;
        }
        if matches!(next, Step::Closed) {
            *self = Self {
                recovery: self.recovery,
                moves: std::mem::take(&mut self.moves),
                ..Default::default()
            };
        } else if matches!(next, Step::Open) && matches!(self.step, Step::Closed) {
            self.step = Step::Open;
        } else {
            self.step = next;
        }
    }

    pub fn select(&mut self, folder: Folder, checked: bool) {
        if self.running.is_some() || !matches!(self.step, Step::Choose) {
            return;
        }
        self.selected.retain(|f| *f != folder);
        if checked
            && self
                .rows
                .iter()
                .any(|r| r.folder == folder && matches!(r.availability, Availability::Local))
        {
            self.selected.push(folder);
        }
    }

    pub fn next_request(&self) -> Option<Request> {
        if self.running.is_some() {
            return None;
        }
        match &self.step {
            Step::Open | Step::Failed(_) => Some(Request::List),
            Step::Choose if !self.selected.is_empty() => {
                let paths = self
                    .rows
                    .iter()
                    .filter(|r| self.selected.contains(&r.folder) && matches!(r.availability, Availability::Local))
                    .filter_map(|r| Some((r.folder, r.path.clone()?)))
                    .collect::<Vec<_>>();
                (paths.len() == self.selected.len()).then_some(Request::Preview(paths))
            }
            Step::Review(approved) => Some(Request::Import(approved.clone())),
            Step::Restore(record) => Some(Request::Restore(record.clone())),
            Step::Resume(record) if !record.movement.progressive() => Some(Request::Resume(record.clone())),
            Step::FinishBackup(record) if record.movement == MoveState::Keep => {
                Some(Request::FinishBackup(record.clone()))
            }
            Step::UseOriginal(record) if record.movement.can_use_original() => {
                Some(Request::UseOriginal(record.clone()))
            }
            Step::Forget(record) if !record.movement.progressive() || self.moves.progress(record.folder).is_none() => {
                Some(Request::Forget(record.clone()))
            }
            _ => None,
        }
    }

    fn recovery_request(&self) -> Option<Request> {
        self.next_request()
            .filter(|request| matches!(request, Request::List | Request::Forget(_) | Request::UseOriginal(_)))
    }

    fn finish(&mut self, result: Result<Response, String>) {
        self.running = None;
        self.step = match result {
            Ok(Response::List { rows, incomplete }) => {
                self.incomplete = incomplete;
                self.selected.retain(|id| {
                    rows.iter()
                        .any(|r| r.folder == *id && matches!(r.availability, Availability::Local))
                });
                self.rows = rows;
                Step::Choose
            }
            Ok(Response::Preview(plan)) => Step::Review(plan),
            Ok(Response::Inactive) => Step::Inactive,
            Ok(Response::Imported(outcomes)) => {
                self.selected.clear();
                self.moves
                    .reports
                    .retain(|report| !outcomes.iter().any(|o| o.folder == report.record.folder));
                Step::Imported(outcomes)
            }
            Ok(Response::Restored(archive)) => Step::Restored(archive),
            Ok(Response::UsedOriginal) => Step::UsedOriginal,
            Ok(Response::Forgotten) => Step::Open,
            Err(error) => Step::Failed(error),
        };
    }
}

impl AppState {
    /// Run separately from the interactive wizard. Uploads can take hours.
    /// The window can be closed while the tray app continues, and the same
    /// journal schedules another attempt on the next launch.
    pub(super) fn resume_profile_moves(&mut self, cx: &mut Context<Self>) {
        let profile = &mut self.migration.profiles;
        if !profile.recovery || profile.moves.scheduled || self.auth.library || self.host.profile_import().is_none() {
            return;
        }
        profile.moves.scheduled = true;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut seconds = 3;
            loop {
                cx.background_executor().timer(Duration::from_secs(seconds)).await;
                let prepared = this.update(cx, |s, cx| {
                    let profile = &mut s.migration.profiles;
                    if s.closed || !profile.recovery || s.bridge.is_none() {
                        profile.moves.scheduled = false;
                        return None;
                    }
                    if !s.auth.signed_in
                        || s.transfers.prefs.paused
                        || s.transfers.prefs_in_flight != 0
                        || s.busy
                        || matches!(
                            profile.step,
                            Step::Restore(_) | Step::UseOriginal(_) | Step::Forget(_) | Step::FinishBackup(_)
                        )
                    {
                        return Some(None);
                    }
                    let engine = s.bridge.clone()?;
                    let cancel = Arc::new(AtomicBool::new(false));
                    profile.moves.cancel = Some(cancel.clone());
                    let activity = Arc::new(MoveActivity::default());
                    profile.moves.activity = Some(activity.clone());
                    let live = Arc::downgrade(&activity);
                    cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                        while live.strong_count() > 0 {
                            cx.background_executor().timer(Duration::from_millis(450)).await;
                            if this
                                .update(cx, |s, cx| {
                                    if matches!(
                                        s.migration.profiles.step,
                                        Step::Imported(_) | Step::Choose | Step::Forget(_)
                                    ) {
                                        cx.notify();
                                    }
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    Some(Some((engine, s.host.clone(), cancel, activity)))
                });
                let Ok(Some(task)) = prepared else { break };
                let Some((engine, host, cancel, activity)) = task else {
                    seconds = 10;
                    continue;
                };
                let result = cx
                    .background_spawn(async move {
                        let system = host
                            .profile_import()
                            .ok_or_else(|| t!("error.not_on_this_system").into_owned())?;
                        Job {
                            system,
                            engine: engine.as_ref(),
                            cancel: &cancel,
                            progress: &activity.progress,
                        }
                        .check_moves_with(&activity.network, |current| {
                            if let Ok(mut folder) = activity.folder.lock() {
                                activity.progress.set_totals(0, 0);
                                activity.progress.update(0, 0, "");
                                *folder = current;
                            }
                        })
                    })
                    .await;
                let again = this.update(cx, |s, cx| {
                    s.migration.profiles.moves.activity = None;
                    let interrupted = s
                        .migration
                        .profiles
                        .moves
                        .cancel
                        .take()
                        .is_some_and(|c| c.load(Ordering::Acquire));
                    let reports = match result {
                        Ok(reports) => reports,
                        Err(error) => {
                            tracing::warn!(target: "bd_app::profile_import", %error, "will retry move confirmation");
                            cx.notify();
                            return true;
                        }
                    };
                    let completed = reports.iter().any(|r| !r.record.movement.pending());
                    // A pause or another import can race with a completed
                    // transition. Keep its result and rescan for new work.
                    let more = s.migration.profiles.apply_reports(reports) || interrupted;
                    s.migration.profiles.moves.scheduled = more;
                    if completed {
                        s.refresh_disk_usage(cx);
                        if s.sync.notice.is_none() {
                            s.sync.notice = Some(Status::info(t!("profile.confirmed")));
                        }
                    }
                    cx.notify();
                    more
                });
                if !matches!(again, Ok(true)) {
                    break;
                }
                seconds = (seconds * 2).min(120);
            }
        })
        .detach();
    }

    pub(crate) fn supports_profile_import(&self) -> bool {
        self.auth.signed_in && self.can_manage_profiles()
    }

    pub(crate) fn can_manage_profiles(&self) -> bool {
        (self.auth.signed_in || self.migration.profiles.recovery)
            && !self.auth.library
            && self.bridge.is_some()
            && self.host.profile_import().is_some()
    }

    /// Offered only on successful setup. Onboarding is already saved so a
    /// decline, closed window or restart never enables an import implicitly.
    pub(crate) fn offer_profile_import(&mut self) {
        if self.supports_profile_import() && self.sync.folder_enabled == Some(true) {
            self.migration.profiles = ProfileState {
                recovery: self.migration.profiles.recovery,
                moves: std::mem::take(&mut self.migration.profiles.moves),
                ..ProfileState::open(true)
            };
        }
    }

    pub(crate) fn profile_step(&mut self, next: Step, cx: &mut Context<Self>) {
        if matches!(
            next,
            Step::Restore(_) | Step::UseOriginal(_) | Step::Forget(_) | Step::FinishBackup(_)
        ) {
            self.migration.profiles.moves.interrupt();
        }
        self.migration.profiles.navigate(next);
        cx.notify();
    }

    pub(crate) fn run_profile_step(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.can_manage_profiles() {
            return;
        }
        let request = if self.auth.signed_in {
            self.migration.profiles.next_request()
        } else {
            self.migration.profiles.recovery_request()
        };
        let Some(request) = request else {
            return;
        };
        if !matches!(request, Request::List | Request::Preview(_)) {
            self.migration.profiles.moves.interrupt();
        }
        let Some(engine) = self.bridge.clone() else { return };
        let host = self.host.clone();
        let label = match &request {
            Request::List | Request::Forget(_) => t!("profile.loading"),
            Request::Preview(_) | Request::Resume(_) | Request::FinishBackup(_) => t!("profile.scanning"),
            Request::Import(plan) if plan.mode == ImportMode::Progressive => t!("profile.preparing_move"),
            Request::Import(_) => t!("profile.copying"),
            Request::Restore(_) => t!("profile.restoring"),
            Request::UseOriginal(_) => t!("profile.returning"),
        }
        .into_owned();
        let running = Arc::new(Running {
            label: label.clone(),
            progress: TaskProgress::default(),
            cancel: AtomicBool::new(false),
        });
        self.migration.profiles.running = Some(running.clone());
        self.busy = true;
        self.status = Status::info(label);
        self.update_menu();
        cx.notify();

        let poll = Arc::downgrade(&running);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while poll.strong_count() > 0 {
                cx.background_executor().timer(Duration::from_millis(180)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let (result, recovery) = cx
                .background_spawn(async move {
                    let result = match host.profile_import() {
                        Some(system) => Job {
                            system,
                            engine: engine.as_ref(),
                            cancel: &running.cancel,
                            progress: &running.progress,
                        }
                        .run(request),
                        None => Err(t!("error.not_on_this_system").into_owned()),
                    };
                    if matches!(result, Ok(Response::Imported(_))) {
                        host.signal();
                    }
                    (
                        result,
                        engine.data_dir().is_some_and(bd_ffi::known_folders::needs_recovery),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.status = this.idle_status();
                if matches!(
                    result,
                    Ok(Response::Imported(_) | Response::Restored(_) | Response::UsedOriginal)
                ) {
                    this.transfers.top_folders = FolderList::Idle;
                    this.refresh_disk_usage(cx);
                }
                this.migration.profiles.recovery = recovery;
                this.migration.profiles.finish(result);
                this.resume_profile_moves(cx);
                if !this.can_manage_profiles() && matches!(this.migration.profiles.step, Step::Open) {
                    this.migration.profiles.navigate(Step::Closed);
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn cancel_profile_step(&self, cx: &mut Context<Self>) {
        if let Some(task) = &self.migration.profiles.running {
            task.cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Response {
        Response::List {
            rows: vec![
                Row {
                    folder: Folder::Documents,
                    path: Some("Documents".into()),
                    availability: Availability::Local,
                },
                Row {
                    folder: Folder::Pictures,
                    path: Some("Pictures".into()),
                    availability: Availability::Blocked("policy".into()),
                },
            ],
            incomplete: vec![],
        }
    }

    #[test]
    fn skipping_setup_and_reopening_from_overview_never_reuses_consent() {
        let mut state = ProfileState::open(true);
        assert!(state.onboarding);
        assert!(matches!(state.next_request(), Some(Request::List)));
        state.finish(Ok(choices()));
        assert!(state.next_request().is_none());
        state.select(Folder::Pictures, true);
        assert!(state.selected.is_empty());
        state.select(Folder::Documents, true);
        state.select(Folder::Documents, true);
        assert!(matches!(state.next_request(), Some(Request::Preview(paths)) if paths.len() == 1));
        state.navigate(Step::Closed);
        assert!(state.next_request().is_none());
        assert!(state.selected.is_empty());
        state.navigate(Step::Open);
        assert!(!state.onboarding);
        assert!(matches!(state.next_request(), Some(Request::List)));
        state.finish(Ok(choices()));
        assert!(state.next_request().is_none());
    }

    #[test]
    fn changing_selection_after_review_requires_a_new_preview() {
        let mut state = ProfileState::open(false);
        state.finish(Ok(choices()));
        state.select(Folder::Documents, true);
        assert!(matches!(state.next_request(), Some(Request::Preview(_))));
        state.finish(Ok(Response::Preview(Preview {
            mode: crate::profile_import::ImportMode::Copy,
            account: "test@example.com".into(),
            items: vec![],
            files: 1,
            bytes: 42,
            cloud_free: None,
            disk_free: 100,
        })));
        assert!(matches!(state.next_request(), Some(Request::Import(_))));
        state.navigate(Step::Choose);
        state.select(Folder::Documents, false);
        assert!(state.next_request().is_none());
        state.select(Folder::Documents, true);
        assert!(matches!(state.next_request(), Some(Request::Preview(_))));
        state.finish(Err("late change".into()));
        assert!(matches!(state.next_request(), Some(Request::List)));
        state.finish(Ok(Response::List {
            rows: vec![],
            incomplete: vec![],
        }));
        assert!(state.selected.is_empty());
    }

    #[test]
    fn recovery_after_expired_auth_keeps_only_local_actions_available() {
        let record = Record {
            folder: Folder::Documents,
            movement: Default::default(),
            account: 1,
            drive_id: "drive".into(),
            remote_id: "remote".into(),
            original: "Documents".into(),
            target: "BetterDrive/Documents".into(),
        };
        let mut state = ProfileState {
            recovery: true,
            ..ProfileState::open(false)
        };
        state.navigate(Step::Closed);
        assert!(state.recovery);
        state.navigate(Step::Open);
        assert!(matches!(state.recovery_request(), Some(Request::List)));
        state.finish(Ok(choices()));
        state.select(Folder::Documents, true);
        assert!(state.recovery_request().is_none());
        state.navigate(Step::Resume(record.clone()));
        assert!(state.recovery_request().is_none());
        state.navigate(Step::Restore(record.clone()));
        assert!(state.recovery_request().is_none());
        state.navigate(Step::UseOriginal(record.clone()));
        assert!(matches!(state.recovery_request(), Some(Request::UseOriginal(_))));
        state.navigate(Step::Forget(record));
        assert!(matches!(state.recovery_request(), Some(Request::Forget(_))));
    }

    #[test]
    fn closing_keeps_the_worker_and_partial_moves_can_only_be_restored() {
        let mut state = ProfileState::open(false);
        let cancel = Arc::new(AtomicBool::new(false));
        state.moves.cancel = Some(cancel.clone());
        state.moves.scheduled = true;
        state.navigate(Step::Closed);
        assert!(state.moves.scheduled);
        assert!(!cancel.load(Ordering::Acquire));
        state.navigate(Step::Open);
        let pending = Record {
            folder: Folder::Documents,
            movement: MoveState::Pending("a".repeat(64)),
            account: 1,
            drive_id: "drive".into(),
            remote_id: "remote".into(),
            original: "Documents".into(),
            target: "BetterDrive/Documents".into(),
        };
        state.finish(Ok(Response::List {
            rows: vec![Row {
                folder: pending.folder,
                path: Some(pending.target.clone()),
                availability: Availability::Imported(pending.clone()),
            }],
            incomplete: vec![],
        }));
        let mut updated = pending;
        for movement in [
            MoveState::Removing("a".repeat(64)),
            MoveState::Complete { leftovers: true },
        ] {
            updated.movement = movement;
            assert_eq!(
                state.apply_reports(vec![MoveReport {
                    record: updated.clone(),
                    waiting: None,
                }]),
                updated.movement.pending()
            );
            assert!(matches!(&state.rows[0].availability, Availability::Imported(current) if current == &updated));
            state.navigate(Step::UseOriginal(updated.clone()));
            assert!(state.next_request().is_none());
            state.navigate(Step::FinishBackup(updated.clone()));
            assert!(state.next_request().is_none());
            state.navigate(Step::Restore(updated.clone()));
            assert!(matches!(state.next_request(), Some(Request::Restore(_))));
        }
        assert_eq!(state.moves.reports.len(), 1);
        state.moves.interrupt();
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn progressive_stop_waits_for_network_cancellation_and_completion_refreshes_the_path() {
        let mut state = ProfileState::open(true);
        let mut record = Record {
            folder: Folder::Documents,
            movement: MoveState::Progressive {
                seal: "f".repeat(64),
                files: 2,
            },
            account: 1,
            drive_id: "drive".into(),
            remote_id: "remote".into(),
            original: "Documents".into(),
            target: "BetterDrive/Documents".into(),
        };
        state.finish(Ok(Response::List {
            rows: vec![Row {
                folder: record.folder,
                path: Some(record.original.clone()),
                availability: Availability::Moving(record.clone()),
            }],
            incomplete: vec![],
        }));
        let activity = Arc::new(MoveActivity::default());
        *activity.folder.lock().unwrap() = Some(record.folder);
        activity.progress.set_totals(2, 0);
        state.moves.activity = Some(activity.clone());
        for step in [
            Step::Resume(record.clone()),
            Step::UseOriginal(record.clone()),
            Step::Forget(record.clone()),
        ] {
            state.navigate(step);
            assert!(state.next_request().is_none());
        }
        state.moves.interrupt();
        assert!(activity.network.is_cancelled());
        state.moves.activity = None;
        assert!(matches!(state.recovery_request(), Some(Request::Forget(_))));
        state.navigate(Step::Choose);
        record.movement = MoveState::Complete { leftovers: false };
        assert!(!state.apply_reports(vec![MoveReport {
            record: record.clone(),
            waiting: None
        }]));
        assert_eq!(state.rows[0].path.as_ref(), Some(&record.target));
        assert!(matches!(&state.rows[0].availability, Availability::Imported(r) if *r == record));
    }

    #[test]
    fn running_job_blocks_duplicate_submits_and_navigation() {
        let mut state = ProfileState::open(false);
        state.running = Some(Arc::new(Running {
            label: String::new(),
            cancel: AtomicBool::new(false),
            progress: TaskProgress::default(),
        }));
        state.navigate(Step::Closed);
        assert!(matches!(state.step, Step::Open));
        assert!(state.next_request().is_none());
        state.finish(Ok(Response::Inactive));
        assert!(matches!(state.step, Step::Inactive));
        assert!(state.next_request().is_none());
    }
}
