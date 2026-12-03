//! Shared progress state, WebSocket correlation hook, and step builder for
//! plugin upload, marketplace install, approval, and update flows.

use crate::{
    app::components::{ProgressIndicator, ProgressSize, ProgressStep, ProgressStepState, ProgressVariant},
    hooks::use_service_context,
    i18n::use_translation,
    model::EventMessage,
    utils::format_bytes,
};
use shared::model::{PluginImportPhase, PluginImportProgressEvent};
use std::{cell::RefCell, rc::Rc};
use yew::{component, hook, html, use_effect_with, use_mut_ref, use_state, Html, Properties, UseStateHandle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportWorkflow {
    /// Local `.tlpx` upload -> extract & validate -> compile.
    FileUpload,
    /// Marketplace download -> extract & validate -> compile.
    MarketplaceStage,
    /// Review approval (`PUT .../approve`) -> validate -> install -> reload.
    Approve { in_place: bool },
    /// Marketplace plugin update (`POST .../update`).
    Update { apply: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportActivityPhase {
    Uploading,
    Server(PluginImportPhase),
}

impl ImportActivityPhase {
    const fn rank(self) -> u8 {
        match self {
            Self::Uploading => 0,
            Self::Server(PluginImportPhase::Downloading) => 1,
            Self::Server(PluginImportPhase::Extracting) => 2,
            Self::Server(PluginImportPhase::Validating) => 3,
            Self::Server(PluginImportPhase::Compiling) => 4,
            Self::Server(PluginImportPhase::Installing) => 5,
            Self::Server(PluginImportPhase::Reloading) => 6,
            Self::Server(PluginImportPhase::Completed | PluginImportPhase::Failed) => 7,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportProgressState {
    pub operation_id: String,
    pub workflow: ImportWorkflow,
    pub phase: ImportActivityPhase,
    pub last_active_phase: ImportActivityPhase,
    pub bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub target_label: Option<String>,
}

/// Handle returned by [`use_plugin_import_progress`] for driving and observing
/// a correlated plugin import/install/update operation.
#[derive(Clone)]
pub struct PluginImportTracker {
    state: UseStateHandle<Option<ImportProgressState>>,
    latest: Rc<RefCell<Option<ImportProgressState>>>,
}

impl PluginImportTracker {
    #[must_use]
    pub fn current(&self) -> Option<ImportProgressState> { (*self.state).clone() }

    pub fn start(
        &self,
        operation_id: String,
        workflow: ImportWorkflow,
        initial_phase: ImportActivityPhase,
        target_label: Option<String>,
    ) {
        let next = ImportProgressState {
            operation_id,
            workflow,
            phase: initial_phase,
            last_active_phase: initial_phase,
            bytes: None,
            total_bytes: None,
            target_label,
        };
        *self.latest.borrow_mut() = Some(next.clone());
        self.state.set(Some(next));
    }

    pub fn update_upload_bytes(&self, operation_id: &str, loaded: u64, total: Option<u64>) {
        let mut guard = self.latest.borrow_mut();
        let Some(current) = guard.as_mut() else {
            return;
        };
        if current.operation_id != operation_id {
            return;
        }
        // Once all upload bytes leave the browser, advance to server extraction immediately
        // so the dialog never stalls at "Uploading 100%" if the WebSocket is unavailable.
        if total.is_some_and(|expected| expected > 0 && loaded >= expected) {
            if current.phase == ImportActivityPhase::Uploading {
                let extracting = ImportActivityPhase::Server(PluginImportPhase::Extracting);
                current.phase = extracting;
                current.last_active_phase = extracting;
            }
            current.bytes = None;
            current.total_bytes = None;
        } else if current.phase == ImportActivityPhase::Uploading {
            current.bytes = Some(loaded);
            current.total_bytes = total;
        } else {
            return;
        }
        self.state.set(Some(current.clone()));
    }

    pub fn finish(&self, operation_id: &str) {
        let mut guard = self.latest.borrow_mut();
        if guard.as_ref().is_some_and(|current| current.operation_id == operation_id) {
            *guard = None;
            self.state.set(None);
        }
    }
}

fn apply_server_event(
    latest: &Rc<RefCell<Option<ImportProgressState>>>,
    state: &UseStateHandle<Option<ImportProgressState>>,
    event: &PluginImportProgressEvent,
) {
    let mut guard = latest.borrow_mut();
    let Some(current) = guard.as_mut() else {
        return;
    };
    if event.operation_id.as_deref() != Some(current.operation_id.as_str()) {
        return;
    }
    let next_phase = ImportActivityPhase::Server(event.phase);
    // Download ticks repeat the same phase; earlier phases must never overwrite a later one.
    if next_phase.rank() < current.phase.rank() {
        return;
    }
    current.phase = next_phase;
    if !matches!(event.phase, PluginImportPhase::Completed | PluginImportPhase::Failed) {
        current.last_active_phase = next_phase;
    }
    current.bytes = event.bytes;
    current.total_bytes = event.total_bytes;
    state.set(Some(current.clone()));
}

/// Subscribes to `EventMessage::PluginImportProgress` for the lifetime of the component
/// and returns a [`PluginImportTracker`] that keeps XHR upload ticks and WebSocket
/// phases synchronized without lost updates.
#[hook]
pub fn use_plugin_import_progress() -> PluginImportTracker {
    let services = use_service_context();
    let state = use_state(|| None::<ImportProgressState>);
    let latest = use_mut_ref(|| None::<ImportProgressState>);

    {
        let services = services.clone();
        let state = state.clone();
        let latest = Rc::clone(&latest);
        use_effect_with((), move |()| {
            let sub_id = services.event.subscribe(move |msg| {
                if let EventMessage::PluginImportProgress(event) = msg {
                    apply_server_event(&latest, &state, &event);
                }
            });
            move || services.event.unsubscribe(sub_id)
        });
    }

    PluginImportTracker { state, latest }
}

/// The i18n key of the active phase status message.
#[must_use]
pub const fn phase_message_key(phase: ImportActivityPhase, workflow: ImportWorkflow) -> &'static str {
    match phase {
        ImportActivityPhase::Uploading => "MESSAGES.PLUGIN_IMPORT_UPLOADING",
        ImportActivityPhase::Server(PluginImportPhase::Downloading) => "MESSAGES.PLUGIN_IMPORT_DOWNLOADING",
        ImportActivityPhase::Server(PluginImportPhase::Extracting) => "MESSAGES.PLUGIN_IMPORT_EXTRACTING",
        ImportActivityPhase::Server(PluginImportPhase::Validating) => "MESSAGES.PLUGIN_IMPORT_VALIDATING",
        ImportActivityPhase::Server(PluginImportPhase::Compiling) => "MESSAGES.PLUGIN_IMPORT_COMPILING",
        ImportActivityPhase::Server(PluginImportPhase::Installing) => {
            if matches!(workflow, ImportWorkflow::Approve { in_place: true }) {
                "MESSAGES.PLUGIN_APPROVING"
            } else {
                "MESSAGES.PLUGIN_IMPORT_INSTALLING"
            }
        }
        ImportActivityPhase::Server(PluginImportPhase::Reloading) => "MESSAGES.PLUGIN_IMPORT_RELOADING",
        ImportActivityPhase::Server(PluginImportPhase::Completed) => match workflow {
            ImportWorkflow::FileUpload | ImportWorkflow::MarketplaceStage | ImportWorkflow::Update { apply: false } => {
                "MESSAGES.PLUGIN_IMPORT_READY_FOR_REVIEW"
            }
            ImportWorkflow::Approve { in_place: true } => "MESSAGES.PLUGIN_APPROVED",
            ImportWorkflow::Approve { in_place: false } => "MESSAGES.PLUGIN_INSTALLED",
            ImportWorkflow::Update { apply: true } => "MESSAGES.PLUGIN_IMPORT_FINISHED",
        },
        ImportActivityPhase::Server(PluginImportPhase::Failed) => "MESSAGES.PLUGIN_UPLOAD_FAILED",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportProgressView {
    pub value: Option<f64>,
    pub max: f64,
    pub label: String,
    pub detail: Option<String>,
    pub steps: Vec<ProgressStep>,
    pub variant: ProgressVariant,
}

fn step_state(active_index: usize, index: usize, failed: bool, completed: bool) -> ProgressStepState {
    if completed {
        ProgressStepState::Completed
    } else if failed && index == active_index {
        ProgressStepState::Error
    } else if index < active_index {
        ProgressStepState::Completed
    } else if index == active_index {
        ProgressStepState::Active
    } else {
        ProgressStepState::Pending
    }
}

fn format_byte_detail(target_label: Option<&str>, bytes: Option<u64>, total: Option<u64>) -> Option<String> {
    let transfer = match (bytes, total) {
        (Some(done), Some(all)) if all > 0 => Some(format!("{} / {}", format_bytes(done), format_bytes(all))),
        (Some(done), _) if done > 0 => Some(format_bytes(done)),
        _ => None,
    };
    match (target_label.filter(|s| !s.trim().is_empty()), transfer) {
        (Some(name), Some(bytes_text)) => Some(format!("{name} — {bytes_text}")),
        (Some(name), None) => Some(name.to_owned()),
        (None, Some(bytes_text)) => Some(bytes_text),
        (None, None) => None,
    }
}

/// Converts [`ImportProgressState`] into display properties for [`ProgressIndicator`].
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn build_progress_view(translate: &dyn Fn(&str) -> String, state: &ImportProgressState) -> ImportProgressView {
    let label = translate(phase_message_key(state.phase, state.workflow));
    let failed = state.phase == ImportActivityPhase::Server(PluginImportPhase::Failed);
    let completed = state.phase == ImportActivityPhase::Server(PluginImportPhase::Completed);
    let variant = if failed {
        ProgressVariant::Danger
    } else if completed {
        ProgressVariant::Success
    } else {
        ProgressVariant::Primary
    };

    let transfer_phase = matches!(
        state.phase,
        ImportActivityPhase::Uploading | ImportActivityPhase::Server(PluginImportPhase::Downloading)
    );
    let (value, max) = if completed {
        (Some(100.0), 100.0)
    } else if transfer_phase {
        match (state.bytes, state.total_bytes) {
            (Some(done), Some(total)) if total > 0 => (Some(done as f64), total as f64),
            _ => (None, 100.0),
        }
    } else {
        (None, 100.0)
    };

    let detail = if transfer_phase {
        format_byte_detail(state.target_label.as_deref(), state.bytes, state.total_bytes)
    } else {
        state.target_label.as_ref().filter(|s| !s.trim().is_empty()).cloned()
    };

    let step_phase = if failed { state.last_active_phase } else { state.phase };

    let (descriptors, active_index): (Vec<(&str, &str)>, usize) = match state.workflow {
        ImportWorkflow::FileUpload => {
            let defs = vec![
                ("upload", "LABEL.PLUGIN_IMPORT_STEP_UPLOAD"),
                ("validate", "LABEL.PLUGIN_IMPORT_STEP_VALIDATE"),
                ("compile", "LABEL.PLUGIN_IMPORT_STEP_COMPILE"),
            ];
            let idx = match step_phase {
                ImportActivityPhase::Uploading => 0,
                ImportActivityPhase::Server(PluginImportPhase::Extracting | PluginImportPhase::Validating) => 1,
                _ => 2,
            };
            (defs, idx)
        }
        ImportWorkflow::MarketplaceStage => {
            let defs = vec![
                ("download", "LABEL.PLUGIN_IMPORT_STEP_DOWNLOAD"),
                ("validate", "LABEL.PLUGIN_IMPORT_STEP_VALIDATE"),
                ("compile", "LABEL.PLUGIN_IMPORT_STEP_COMPILE"),
            ];
            let idx = match step_phase {
                ImportActivityPhase::Server(PluginImportPhase::Downloading) => 0,
                ImportActivityPhase::Server(PluginImportPhase::Extracting | PluginImportPhase::Validating) => 1,
                _ => 2,
            };
            (defs, idx)
        }
        ImportWorkflow::Approve { .. } => {
            let defs = vec![
                ("validate", "LABEL.PLUGIN_IMPORT_STEP_VALIDATE"),
                ("install", "LABEL.PLUGIN_IMPORT_STEP_INSTALL"),
                ("reload", "LABEL.PLUGIN_IMPORT_STEP_RELOAD"),
            ];
            let idx = match step_phase {
                ImportActivityPhase::Server(PluginImportPhase::Validating | PluginImportPhase::Compiling) => 0,
                ImportActivityPhase::Server(PluginImportPhase::Installing) => 1,
                _ => 2,
            };
            (defs, idx)
        }
        ImportWorkflow::Update { apply } => {
            let mut defs = vec![
                ("download", "LABEL.PLUGIN_IMPORT_STEP_DOWNLOAD"),
                ("validate", "LABEL.PLUGIN_IMPORT_STEP_VALIDATE"),
                ("compile", "LABEL.PLUGIN_IMPORT_STEP_COMPILE"),
            ];
            if apply {
                defs.push(("install", "LABEL.PLUGIN_IMPORT_STEP_INSTALL"));
                defs.push(("reload", "LABEL.PLUGIN_IMPORT_STEP_RELOAD"));
            }
            let idx = match step_phase {
                ImportActivityPhase::Server(PluginImportPhase::Downloading) => 0,
                ImportActivityPhase::Server(PluginImportPhase::Extracting | PluginImportPhase::Validating) => 1,
                ImportActivityPhase::Server(PluginImportPhase::Compiling) => 2,
                ImportActivityPhase::Server(PluginImportPhase::Installing) if apply => 3,
                _ if apply => 4,
                _ => 2,
            };
            (defs, idx)
        }
    };

    let steps = descriptors
        .into_iter()
        .enumerate()
        .map(|(index, (id, key))| {
            ProgressStep::new(id, translate(key), step_state(active_index, index, failed, completed))
        })
        .collect();

    ImportProgressView { value, max, label, detail, steps, variant }
}

#[derive(Properties, Clone, PartialEq, Eq)]
pub struct PluginImportProgressProps {
    pub state: ImportProgressState,
    #[prop_or_default]
    pub size: ProgressSize,
}

#[component]
pub fn PluginImportProgress(props: &PluginImportProgressProps) -> Html {
    let translate = use_translation();
    let view = build_progress_view(&|key| translate.t(key), &props.state);
    html! {
        <ProgressIndicator
            value={view.value}
            max={view.max}
            label={Some(view.label)}
            detail={view.detail}
            steps={view.steps}
            variant={view.variant}
            size={props.size}
        />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(key: &str) -> String { key.to_string() }

    fn state(
        workflow: ImportWorkflow,
        phase: ImportActivityPhase,
        bytes: Option<u64>,
        total_bytes: Option<u64>,
    ) -> ImportProgressState {
        ImportProgressState {
            operation_id: "op-1".to_string(),
            workflow,
            phase,
            last_active_phase: phase,
            bytes,
            total_bytes,
            target_label: Some("matchday".to_string()),
        }
    }

    #[test]
    fn file_upload_shows_determinate_bytes_then_indeterminate_compile_steps() {
        let uploading = build_progress_view(
            &translate,
            &state(ImportWorkflow::FileUpload, ImportActivityPhase::Uploading, Some(512), Some(1024)),
        );
        assert_eq!(uploading.value, Some(512.0));
        assert_eq!(uploading.max, 1024.0);
        assert_eq!(uploading.label, "MESSAGES.PLUGIN_IMPORT_UPLOADING");
        assert_eq!(uploading.steps[0].state, ProgressStepState::Active);
        assert_eq!(uploading.steps[1].state, ProgressStepState::Pending);
        assert_eq!(uploading.steps[2].state, ProgressStepState::Pending);
        assert!(uploading.detail.as_deref().is_some_and(|d| d.contains("matchday")));

        let compiling = build_progress_view(
            &translate,
            &state(ImportWorkflow::FileUpload, ImportActivityPhase::Server(PluginImportPhase::Compiling), None, None),
        );
        assert_eq!(compiling.value, None);
        assert_eq!(compiling.label, "MESSAGES.PLUGIN_IMPORT_COMPILING");
        assert_eq!(compiling.steps[0].state, ProgressStepState::Completed);
        assert_eq!(compiling.steps[1].state, ProgressStepState::Completed);
        assert_eq!(compiling.steps[2].state, ProgressStepState::Active);
    }

    #[test]
    fn marketplace_download_handles_known_and_unknown_content_length() {
        let known = build_progress_view(
            &translate,
            &state(
                ImportWorkflow::MarketplaceStage,
                ImportActivityPhase::Server(PluginImportPhase::Downloading),
                Some(256),
                Some(1024),
            ),
        );
        assert_eq!(known.value, Some(256.0));
        assert_eq!(known.max, 1024.0);

        let unknown = build_progress_view(
            &translate,
            &state(
                ImportWorkflow::MarketplaceStage,
                ImportActivityPhase::Server(PluginImportPhase::Downloading),
                Some(256),
                None,
            ),
        );
        assert_eq!(unknown.value, None);
    }

    #[test]
    fn approve_and_update_track_install_and_reload_steps() {
        let reloading = build_progress_view(
            &translate,
            &state(
                ImportWorkflow::Approve { in_place: false },
                ImportActivityPhase::Server(PluginImportPhase::Reloading),
                None,
                None,
            ),
        );
        assert_eq!(reloading.steps.len(), 3);
        assert_eq!(reloading.steps[0].state, ProgressStepState::Completed);
        assert_eq!(reloading.steps[1].state, ProgressStepState::Completed);
        assert_eq!(reloading.steps[2].state, ProgressStepState::Active);

        let update_apply = build_progress_view(
            &translate,
            &state(
                ImportWorkflow::Update { apply: true },
                ImportActivityPhase::Server(PluginImportPhase::Installing),
                None,
                None,
            ),
        );
        assert_eq!(update_apply.steps.len(), 5);
        assert_eq!(update_apply.steps[3].state, ProgressStepState::Active);
        assert_eq!(update_apply.steps[4].state, ProgressStepState::Pending);
    }

    #[test]
    fn phase_rank_never_regresses_from_compile_back_to_upload() {
        assert!(
            ImportActivityPhase::Server(PluginImportPhase::Compiling).rank() > ImportActivityPhase::Uploading.rank()
        );
        assert!(
            ImportActivityPhase::Server(PluginImportPhase::Reloading).rank()
                > ImportActivityPhase::Server(PluginImportPhase::Installing).rank()
        );
    }

    #[test]
    fn failed_phase_marks_last_active_step_as_error() {
        let mut current = state(
            ImportWorkflow::MarketplaceStage,
            ImportActivityPhase::Server(PluginImportPhase::Validating),
            None,
            None,
        );
        current.phase = ImportActivityPhase::Server(PluginImportPhase::Failed);

        let view = build_progress_view(&translate, &current);
        assert_eq!(view.variant, ProgressVariant::Danger);
        assert_eq!(view.steps[0].state, ProgressStepState::Completed);
        assert_eq!(view.steps[1].state, ProgressStepState::Error);
        assert_eq!(view.steps[2].state, ProgressStepState::Pending);
    }

    #[test]
    fn completed_phase_label_reflects_each_workflow() {
        let completed = ImportActivityPhase::Server(PluginImportPhase::Completed);
        let label_for = |workflow| build_progress_view(&translate, &state(workflow, completed, None, None)).label;

        assert_eq!(label_for(ImportWorkflow::FileUpload), "MESSAGES.PLUGIN_IMPORT_READY_FOR_REVIEW");
        assert_eq!(label_for(ImportWorkflow::MarketplaceStage), "MESSAGES.PLUGIN_IMPORT_READY_FOR_REVIEW");
        assert_eq!(label_for(ImportWorkflow::Update { apply: false }), "MESSAGES.PLUGIN_IMPORT_READY_FOR_REVIEW");
        assert_eq!(label_for(ImportWorkflow::Approve { in_place: true }), "MESSAGES.PLUGIN_APPROVED");
        assert_eq!(label_for(ImportWorkflow::Approve { in_place: false }), "MESSAGES.PLUGIN_INSTALLED");
        assert_eq!(label_for(ImportWorkflow::Update { apply: true }), "MESSAGES.PLUGIN_IMPORT_FINISHED");
    }
}
