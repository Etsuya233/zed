use zed_extension_api as zed;

struct JavaLightNav;

impl zed::Extension for JavaLightNav {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        let command = worktree.which("jls-nav").ok_or_else(|| {
            "Install the patched JLS launcher as jls-nav on PATH".to_string()
        })?;
        Ok(zed::Command {
            command,
            args: vec![],
            env: vec![("JLS_NAV_ONLY".into(), "1".into())],
        })
    }

    fn language_server_workspace_configuration(
        &mut self,
        server: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<Option<zed::serde_json::Value>> {
        zed::settings::LspSettings::for_worktree(server.as_ref(), worktree)
            .map(|settings| settings.settings)
    }
}

zed::register_extension!(JavaLightNav);
