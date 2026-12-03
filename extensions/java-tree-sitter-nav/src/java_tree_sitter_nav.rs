use zed_extension_api as zed;

struct JavaTreeSitterNav;

impl zed::Extension for JavaTreeSitterNav {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        let command = worktree.which("java-tree-sitter-nav").ok_or_else(|| {
            "Install the native java-tree-sitter-nav binary or configure lsp.java-tree-sitter-nav.binary.path".to_string()
        })?;
        Ok(zed::Command {
            command,
            args: vec![],
            env: vec![],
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

zed::register_extension!(JavaTreeSitterNav);
