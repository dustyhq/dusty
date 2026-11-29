//! Package installation and activation in the application.

use crate::app::App;
use crate::app::TrustedAction;
use crate::app::notifications::ProgressNotice;
use crate::app::picker::PickerPayload;
use crate::app::windows::NavigationStamp;
use crate::app::workspace::WorkspaceVersion;
use crate::telemetry::LogLevel;
use crate::tools::PackageOperation;
use crate::tools::RegistryRequest;
use crate::tools::RegistryResult;
use crate::workspace::PickerAction;
use crate::workspace::PickerItem;
use crate::workspace::PickerItemId;
use std::collections::BTreeMap;
use std::path::PathBuf;

impl App {
    pub(in crate::app) fn install_package_after_validation(
        &mut self,
        package_manifest: PathBuf,
        plugin_manifest: PathBuf,
        component: PathBuf,
        update: bool,
    ) {
        let root = self.state.workspace_root.clone();
        let absolute = |path: PathBuf| {
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        };
        let operation = PackageOperation::Install {
            package_manifest: absolute(package_manifest),
            plugin_manifest: absolute(plugin_manifest),
            component: absolute(component),
            roots: self
                .workspace
                .roots()
                .iter()
                .map(|root| root.identity.canonical_path.clone())
                .collect(),
            limits: self.plugin_limits(),
            update,
        };
        if let Err(error) = self.extension.request_package(operation) {
            self.show_error(error)
        }
    }
}

pub(in crate::app) struct RegistryPresentation {
    id: u64,
    workspace: WorkspaceVersion,
    settings: u64,
    navigation: NavigationStamp,
    capture: std::sync::Arc<()>,
}

impl App {
    pub(in crate::app) fn cancel_registry_presentation(&mut self) {
        if self.registry_presentation.take().is_some() {
            self.finish_progress_notice(ProgressNotice::Registry);
        }
    }

    pub(in crate::app) fn request_registry(&mut self, request: RegistryRequest, install: bool) {
        self.cancel_registry_presentation();
        match self.extension.request_registry(request, install) {
            Ok(id) if !install => {
                self.registry_presentation = Some(RegistryPresentation {
                    id,
                    workspace: self.workspace.version(),
                    settings: self.configuration.binding_revision(),
                    navigation: self
                        .window_session
                        .navigation_stamp(self.state.window_version(), self.state.active_view()),
                    capture: self.input.capture_epoch(),
                });
                self.start_progress_notice(
                    ProgressNotice::Registry,
                    self.message("package_registry_loading", &[]),
                );
            }
            Ok(_) => {}
            Err(_) => self.show_error(self.message("package_registry_failed", &[])),
        }
    }
}

impl App {
    pub(in crate::app) fn process_registry_events(&mut self) {
        if self.registry_presentation.as_ref().is_some_and(|pending| {
            pending.workspace != self.workspace.version()
                || pending.settings != self.configuration.binding_revision()
                || !self.input.capture_current(&pending.capture)
                || !self.window_session.navigation_current(
                    &pending.navigation,
                    &self.state.window_version(),
                    self.state.active_view(),
                )
        }) {
            self.cancel_registry_presentation();
        }
        for update in self.extension.poll_registry() {
            self.apply_registry_update(update);
        }
    }

    fn apply_registry_update(&mut self, update: crate::app::plugins::RegistryUpdate) {
        use crate::app::plugins::RegistryUpdate;
        match update {
            RegistryUpdate::Present(id, result) => {
                if self
                    .registry_presentation
                    .as_ref()
                    .map(|pending| pending.id)
                    != Some(id)
                {
                    return;
                }
                self.cancel_registry_presentation();
                let Ok(result) = result else {
                    self.show_error(self.message("package_registry_failed", &[]));
                    return;
                };
                match *result {
                    RegistryResult::Search(result) => {
                        let items = result
                            .packages
                            .into_iter()
                            .enumerate()
                            .map(|(index, package)| {
                                (
                                    PickerItem {
                                        badge: String::new(),
                                        kind: crate::workspace::PickerItemKind::Entry,
                                        id: PickerItemId(format!(
                                            "registry:{index}:{}/{}",
                                            package.publisher, package.name
                                        )),
                                        label: format!("{}/{}", package.publisher, package.name),
                                        detail: format!(
                                            "{}{}",
                                            package.version,
                                            if package.yanked { " · Withdrawn" } else { "" }
                                        ),
                                        source: package.description.clone(),
                                        action: PickerAction::None,
                                    },
                                    PickerPayload::RegistrySummary(package),
                                )
                            })
                            .collect();
                        self.install_picker(
                            self.message("package_registry_search_title", &[]),
                            items,
                        );
                    }
                    RegistryResult::Show(metadata) => {
                        let label = format!("{}/{}", metadata.publisher, metadata.name);
                        let detail = format!("{} · {}", metadata.version, metadata.artifact_sha256);
                        self.install_picker(
                            self.message("package_registry_show_title", &[]),
                            vec![(
                                PickerItem {
                                    badge: String::new(),
                                    kind: crate::workspace::PickerItemKind::Entry,
                                    id: PickerItemId(format!("registry-show:{label}")),
                                    label,
                                    detail,
                                    source: metadata.artifact_path.clone(),
                                    action: PickerAction::None,
                                },
                                PickerPayload::RegistryMetadata(Box::new(metadata)),
                            )],
                        );
                    }
                    RegistryResult::Artifact { .. } => {
                        self.show_error(self.message("package_registry_failed", &[]));
                    }
                }
            }
            RegistryUpdate::ValidateArtifact => match self.workspace.execution_allowed() {
                Ok(()) => self.run_trusted(TrustedAction::PrepareRegistryArtifact),
                Err(failure) => {
                    self.show_workspace_failure(failure);
                    self.extension.discard_artifact();
                }
            },
            RegistryUpdate::Error(error) => {
                self.health.record(
                    LogLevel::Error,
                    "packages",
                    "registry-request-failed",
                    BTreeMap::from([("error".into(), error)]),
                );
                self.show_error(self.message("package_registry_failed", &[]));
            }
        }
    }
}

impl App {
    pub(in crate::app) fn process_package_events(&mut self) {
        let pending = self.pending_keymap_providers();
        let updates = self.extension.poll_packages(
            self.plugin_limits(),
            &self.configuration.settings().plugins,
            self.workspace.safe_mode(),
        );
        self.apply_extension_updates(updates);
        self.report_settled_keymap_providers(&pending);
    }
}

impl App {
    pub(in crate::app) fn apply_extension_updates(
        &mut self,
        updates: Vec<crate::app::plugins::ExtensionUpdate>,
    ) {
        use crate::app::plugins::ExtensionUpdate;
        for update in updates {
            match update {
                ExtensionUpdate::Remove(plugin, load) => {
                    self.remove_plugin_contributions(&plugin, load)
                }
                ExtensionUpdate::Error(error) => self.show_error(error),
                ExtensionUpdate::PublishPackage(plugin, load, package) => {
                    self.publish_package(plugin, load, package)
                }
                ExtensionUpdate::PackageProblem {
                    message,
                    diagnostic,
                } => {
                    self.health.record(
                        LogLevel::Error,
                        "packages",
                        "package-failed",
                        BTreeMap::from([("error".into(), diagnostic)]),
                    );
                    self.show_error(message);
                }
                ExtensionUpdate::Conflict(plugin) => {
                    self.show_error(self.message("package_plugin_conflict", &[("plugin", plugin)]))
                }
                ExtensionUpdate::Message(key, arguments) => {
                    self.notify_message(self.message(key, &arguments), false)
                }
                ExtensionUpdate::Lock(lock) => {
                    let items: Vec<_> = lock
                        .packages
                        .into_iter()
                        .enumerate()
                        .map(|(index, package)| {
                            (
                                PickerItem {
                                    badge: String::new(),
                                    kind: crate::workspace::PickerItemKind::Entry,
                                    id: PickerItemId(format!("package:{index}:{}", package.name)),
                                    label: package.name,
                                    detail: package.version,
                                    source: "package".into(),
                                    action: PickerAction::None,
                                },
                                PickerPayload::Command(String::new()),
                            )
                        })
                        .collect();
                    let empty = items.is_empty();
                    self.install_picker(self.message("package_picker_title", &[]), items);
                    if empty {
                        self.search
                            .set_picker_footer(self.message("package_picker_empty", &[]));
                        self.sync_picker_ui();
                    }
                }
                ExtensionUpdate::Failed { operation, error } => {
                    self.health.record(
                        LogLevel::Error,
                        "packages",
                        "operation-failed",
                        BTreeMap::from([
                            ("operation".into(), operation.clone()),
                            ("error".into(), error.clone()),
                        ]),
                    );
                    self.show_error(self.message(
                        "package_operation_failed",
                        &[("operation", operation), ("diagnostic", error)],
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::plugins::RegistryUpdate;
    use crate::app::tests::app;

    #[test]
    fn registry_keeps_the_picker_until_the_current_reply_arrives() {
        let (_dirs, mut app) = app();
        app.install_picker("Keep this picker".into(), Vec::new());
        let picker = app.search.picker_epoch().unwrap().clone();
        // An empty query is rejected before making a network request.
        let request = || RegistryRequest::Search {
            query: String::new(),
        };
        app.request_registry(request(), false);
        let old_id = app.registry_presentation.as_ref().unwrap().id;
        app.request_registry(request(), false);
        let current_id = app.registry_presentation.as_ref().unwrap().id;
        let empty_result = || {
            Ok(Box::new(RegistryResult::Search(
                crate::tools::RegistrySearchResponse {
                    schema: 1,
                    packages: Vec::new(),
                },
            )))
        };
        app.apply_registry_update(RegistryUpdate::Present(old_id, empty_result()));
        assert!(app.search.owns_picker_epoch(&picker));
        assert!(app.ui.notification.is_none());

        app.apply_registry_update(RegistryUpdate::Present(current_id, empty_result()));
        assert!(!app.search.owns_picker_epoch(&picker));
        assert_eq!(
            app.ui.picker.as_ref().unwrap().title,
            "Official package registry"
        );
    }
}
