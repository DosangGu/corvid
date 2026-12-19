use super::*;

impl WorkspaceView {
    pub(crate) fn apply_plugin_registry_reload(
        &mut self,
        registry: corvid_extension_host::ExtensionRegistry,
        commands: Vec<corvid_extension_host::CommandEntryState>,
        cx: &mut Context<Self>,
    ) {
        self.extensions = registry;
        self.plugin_commands = commands;
        cx.notify();
    }

    pub(crate) fn apply_plugin_commands_update(
        &mut self,
        commands: Vec<corvid_extension_host::CommandEntryState>,
        cx: &mut Context<Self>,
    ) {
        self.plugin_commands = commands;
        cx.notify();
    }

    pub(crate) fn invoke_plugin_action(
        &mut self,
        plugin_id: &str,
        action_id: &str,
        origin: corvid_extension_host::ActionOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        if let Err(err) = self.extensions.authorize_action(plugin_id, origin) {
            self.set_error(
                crate::error_format::sanitize_desktop_message(&err.to_string()),
                cx,
            );
            return;
        }
        if let Some(plugin) = self
            .extensions
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .cloned()
        {
            if plugin
                .manifest
                .kind
                .contains(&corvid_extension_host::PluginKind::UiSurface)
                && let Err(err) = self.extensions.authorize_surface(plugin_id)
            {
                self.set_error(
                    crate::error_format::sanitize_desktop_message(&err.to_string()),
                    cx,
                );
                return;
            }
            if let Err(err) = self.windows.invoke_external_plugin_action(
                window.window_handle().window_id(),
                &plugin,
                action_id,
                cx,
            ) {
                self.set_error(crate::error_format::format_desktop_error(&err), cx);
            }
        } else {
            self.set_error(
                format!("Plugin action '{plugin_id}:{action_id}' is not available."),
                cx,
            );
        }
    }
}
