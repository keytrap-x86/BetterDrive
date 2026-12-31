//! Windows local folder selection is per account. The optional final setup
//! screen and the permanent Overview action share the exact same flow.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bd_ffi::known_folders::{Folder, MoveState, Record};
use futures::StreamExt as _;
use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;

use crate::host::{TaskProgress, TaskProgressSnapshot};
use crate::profile_import::{
    Availability, ImportMode, Job, MoveReport, Outcome, Preview, Request, Response, Row, SpaceCheck,
};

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
    pub space: Option<Result<SpaceCheck, String>>,
    // Keep completed sizes through a burst of edits, independently of the
    // current worker. A refresh or a new set of Windows paths discards them.
    pub(super) space_cache: Vec<(Folder, u64, u64)>,
    pub(super) space_cancel: Option<Arc<AtomicBool>>,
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
        self.clear_space();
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

    fn clear_space(&mut self) {
        self.space_cache.clear();
        self.cancel_space();
    }

    fn cancel_space(&mut self) {
        if let Some(cancel) = self.space_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.space = None;
    }

    fn select(&mut self, folder: Folder, checked: bool) {
        if self.running.is_some() || !matches!(self.step, Step::Choose) {
            return;
        }
        self.cancel_space();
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

    fn selection(&self) -> Option<Vec<(Folder, std::path::PathBuf)>> {
        if self.selected.is_empty() || !matches!(self.step, Step::Choose) {
            return None;
        }
        let paths = self
            .rows
            .iter()
            .filter(|r| self.selected.contains(&r.folder) && matches!(r.availability, Availability::Local))
            .filter_map(|r| Some((r.folder, r.path.clone()?)))
            .collect::<Vec<_>>();
        (paths.len() == self.selected.len()).then_some(paths)
    }

    pub fn space_ready(&self) -> bool {
        matches!(&self.space, Some(Ok(check)) if !check.measuring && !check.insufficient())
    }

    fn finish_space(&mut self, token: &Arc<AtomicBool>, result: Result<SpaceCheck, String>) {
        if self
            .space_cancel
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, token))
        {
            if let Ok(check) = &result {
                for &(folder, bytes, upload) in &check.folders {
                    if !self.space_cache.iter().any(|(id, ..)| *id == folder) {
                        self.space_cache.push((folder, bytes, upload));
                    }
                }
            }
            if !matches!(&result, Ok(check) if check.measuring) {
                self.space_cancel = None;
            }
            self.space = Some(result);
        }
    }

    pub fn next_request(&self) -> Option<Request> {
        if self.running.is_some() {
            return None;
        }
        match &self.step {
            Step::Open | Step::Failed(_) => Some(Request::List),
            Step::Choose if self.space_ready() => Some(Request::Preview {
                selection: self.selection()?,
                upload: self.space.as_ref()?.as_ref().ok()?.upload,
            }),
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
        self.clear_space();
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
        self.auth.signed_in && !self.auth.library && self.can_view_profiles()
    }

    pub(crate) fn can_view_profiles(&self) -> bool {
        (self.auth.signed_in || (!self.auth.library && self.migration.profiles.recovery))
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
        if matches!(self.migration.profiles.step, Step::Choose) {
            self.refresh_profile_space(cx);
        }
        cx.notify();
    }

    pub(crate) fn select_profile_folder(&mut self, folder: Folder, checked: bool, cx: &mut Context<Self>) {
        self.migration.profiles.select(folder, checked);
        self.check_profile_space(cx);
    }

    pub(crate) fn refresh_profile_space(&mut self, cx: &mut Context<Self>) {
        self.migration.profiles.clear_space();
        self.check_profile_space(cx);
    }

    /// Keep the picker interactive. A quick series of clicks should only
    /// issue one account request, and superseded results must never enable Review.
    fn check_profile_space(&mut self, cx: &mut Context<Self>) {
        let profile = &mut self.migration.profiles;
        let previous = profile.space_cache.clone();
        cx.notify();
        let Some(selection) = profile.selection() else { return };
        if !self.auth.signed_in || !self.can_view_profiles() {
            return;
        }
        let Some(engine) = self.bridge.clone() else { return };
        let host = self.host.clone();
        let token = Arc::new(AtomicBool::new(false));
        self.migration.profiles.space_cancel = Some(token.clone());
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            if token.load(Ordering::Acquire) {
                return;
            }
            let cancel = token.clone();
            let (tx, mut rx) = futures::channel::mpsc::unbounded();
            let task = cx.background_spawn(async move {
                let system = host
                    .profile_import()
                    .ok_or_else(|| t!("error.not_on_this_system").into_owned())?;
                Job {
                    system,
                    engine: engine.as_ref(),
                    cancel: &cancel,
                    progress: &TaskProgress::default(),
                }
                .check_space(&selection, &previous, |partial| {
                    let _ = tx.unbounded_send(partial.clone());
                })
            });
            while let Some(partial) = rx.next().await {
                if token.load(Ordering::Acquire) {
                    break;
                }
                let _ = this.update(cx, |s, cx| {
                    s.migration.profiles.finish_space(&token, Ok(partial));
                    cx.notify();
                });
            }
            let result = task.await;
            let _ = this.update(cx, |s, cx| {
                s.migration.profiles.finish_space(&token, result);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn profile_request(&self) -> Option<Request> {
        if self.busy || !self.can_view_profiles() {
            return None;
        }
        if self.auth.library {
            // Libraries expose a size comparison only. Never accept import,
            // recovery or shell redirect requests from this panel.
            self.migration
                .profiles
                .next_request()
                .filter(|r| matches!(r, Request::List))
        } else if self.auth.signed_in {
            self.migration.profiles.next_request()
        } else {
            self.migration.profiles.recovery_request()
        }
    }

    pub(crate) fn run_profile_step(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.profile_request() else { return };
        if !matches!(request, Request::List | Request::Preview { .. }) {
            self.migration.profiles.moves.interrupt();
        }
        let Some(engine) = self.bridge.clone() else { return };
        let host = self.host.clone();
        let label = match &request {
            Request::List | Request::Forget(_) => t!("profile.loading"),
            Request::Preview { .. } | Request::Resume(_) | Request::FinishBackup(_) => t!("profile.scanning"),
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
                if matches!(this.migration.profiles.step, Step::Choose) {
                    this.refresh_profile_space(cx);
                }
                this.resume_profile_moves(cx);
                if !this.can_view_profiles() && matches!(this.migration.profiles.step, Step::Open) {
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
        assert!(state.next_request().is_none());
        state.space = Some(Ok(SpaceCheck::default()));
        assert!(matches!(state.next_request(), Some(Request::Preview { selection, .. }) if selection.len() == 1));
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
    fn partial_sizes_never_unlock_review_and_finished_folders_survive_rapid_edits() {
        let mut state = ProfileState::open(false);
        state.finish(Ok(choices()));
        state.select(Folder::Documents, true);
        let token = Arc::new(AtomicBool::new(false));
        state.space_cancel = Some(token.clone());
        let mut check = SpaceCheck {
            measuring: true,
            cloud_free: Some(40),
            ..Default::default()
        };
        state.finish_space(&token, Ok(check.clone()));
        assert!(state.next_request().is_none());
        check.folders.push((Folder::Documents, 22, 20));
        check.measuring = false;
        state.finish_space(&token, Ok(check.clone()));
        assert!(state.space_ready());
        state.select(Folder::Documents, false);
        state.select(Folder::Documents, true);
        assert_eq!(state.space_cache, check.folders);
        assert!(state.next_request().is_none());
        state.navigate(Step::Closed);
        assert!(state.space_cache.is_empty());
    }

    #[test]
    fn stale_capacity_results_and_known_shortfalls_cannot_start_a_review() {
        let mut state = ProfileState::open(false);
        state.finish(Ok(choices()));
        state.select(Folder::Documents, true);
        let stale = Arc::new(AtomicBool::new(false));
        state.space_cancel = Some(stale.clone());
        state.select(Folder::Documents, false);
        assert!(stale.load(Ordering::Acquire));
        state.select(Folder::Documents, true);
        let fresh = Arc::new(AtomicBool::new(false));
        state.space_cancel = Some(fresh.clone());
        state.finish_space(&stale, Ok(SpaceCheck::default()));
        assert!(state.space.is_none());
        assert!(state.next_request().is_none());
        let mut check = SpaceCheck {
            upload: 25,
            cloud_free: Some(24),
            ..Default::default()
        };
        state.finish_space(&fresh, Ok(check.clone()));
        assert!(!state.space_ready());
        assert!(state.next_request().is_none());
        state.space = Some(Err("offline".to_owned()));
        assert!(state.next_request().is_none());
        check.cloud_free = Some(25);
        state.space = Some(Ok(check));
        assert!(matches!(
            state.next_request(),
            Some(Request::Preview { upload: 25, .. })
        ));
    }

    #[test]
    fn changing_selection_after_review_requires_a_new_preview() {
        let mut state = ProfileState::open(false);
        state.finish(Ok(choices()));
        state.select(Folder::Documents, true);
        state.space = Some(Ok(SpaceCheck::default()));
        assert!(matches!(state.next_request(), Some(Request::Preview { .. })));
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
        assert!(state.next_request().is_none());
        state.space = Some(Ok(SpaceCheck::default()));
        assert!(matches!(state.next_request(), Some(Request::Preview { .. })));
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
