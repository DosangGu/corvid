use super::*;

impl WorkspaceView {
    pub(crate) fn apply_plugin_toolbar_upsert(
        &mut self,
        item: corvid_extension_host::ToolbarItemState,
        cx: &mut Context<Self>,
    ) {
        if self.extensions.upsert_toolbar_item(item).is_ok() {
            cx.notify();
        }
    }

    pub(crate) fn apply_plugin_registry_reload(
        &mut self,
        registry: corvid_extension_host::ExtensionRegistry,
        cx: &mut Context<Self>,
    ) {
        self.extensions = registry;
        cx.notify();
    }

    pub(crate) fn apply_plugin_toolbar_remove(
        &mut self,
        plugin_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self
            .extensions
            .remove_toolbar_item(plugin_id, item_id)
            .is_ok_and(|removed| removed)
        {
            cx.notify();
        }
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
            self.error = Some(err.to_string());
            cx.notify();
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
                self.error = Some(err.to_string());
                cx.notify();
                return;
            }
            if let Err(err) = self.windows.invoke_external_plugin_action(
                window.window_handle().window_id(),
                &plugin,
                action_id,
            ) {
                self.error = Some(format!("{err:#}"));
                cx.notify();
            }
        } else {
            self.error = Some(format!(
                "Plugin action '{plugin_id}:{action_id}' is not available."
            ));
            cx.notify();
        }
    }
}
