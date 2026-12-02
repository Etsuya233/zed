use anyhow::{Context as _, Result};
use buffer_diff::BufferDiff;
use collections::HashMap;
use editor::{
    Addon, DiffStyleControls, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer,
    MultiBuffer, RowExt, SelectionEffects, SplittableEditor,
    display_map::{Block, DisplayPoint, DisplayRow, DisplaySnapshot, ToDisplayPoint},
    hover_markdown_style, multibuffer_context_lines,
    scroll::ScrollAnchor,
};
use futures_lite::future::yield_now;
use git::repository::{CommitDetails, RepoPath};
use git::status::{FileStatus, StatusCode, TrackedStatus};
use git::{
    BuildCommitPermalinkParams, GitHostingProviderRegistry, GitRemote, Oid, ParsedGitRemote,
    parse_git_remote_url,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Context, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, PromptLevel, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Task, WeakEntity, Window, actions,
};
use language::{
    Buffer, BufferId, Capability, DiskState, File, LanguageRegistry, LineEnding,
    OffsetRangeExt as _, ReplicaId, Rope, TextBuffer,
};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use multi_buffer::{Anchor, ExcerptBoundaryInfo, MultiBufferSnapshot, PathKey};
use project::{
    Project, ProjectPath, WorktreeId,
    git_store::{CommitDiff, CommitFile, Repository, UnshallowState},
};
use settings::{DiffViewStyle, Settings};
use std::{
    any::{Any, TypeId},
    collections::BTreeMap,
    ops::Range,
    path::PathBuf,
    sync::Arc,
};
use theme::ActiveTheme;
use ui::{
    ContextMenu, CopyButton, DiffStat, Disclosure, Divider, Toggleable as _, Tooltip, prelude::*,
};
use util::{ResultExt, paths::PathStyle, rel_path::RelPath, truncate_and_trailoff};
use workspace::item::TabTooltipContent;
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace, item::ItemEvent, notifications::NotifyTaskExt, pane::SaveIntent,
    searchable::SearchableItemHandle,
};

use crate::commit_tooltip::CommitAvatar;
use crate::git_panel::GitPanel;

actions!(
    git,
    [
        ApplyCurrentStash,
        PopCurrentStash,
        DropCurrentStash,
        OpenFileAtHead,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ApplyCurrentStash, window, cx| {
            CommitView::apply_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &DropCurrentStash, window, cx| {
            CommitView::remove_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &PopCurrentStash, window, cx| {
            CommitView::pop_stash(workspace, window, cx);
        });
    })
    .detach();
}

pub struct CommitView {
    commit: CommitDetails,
    base: Option<Oid>,
    editor: Entity<SplittableEditor>,
    description: Option<Entity<Markdown>>,
    message_expanded: bool,
    stash: Option<usize>,
    multibuffer: Entity<MultiBuffer>,
    repository: Entity<Repository>,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    remote: Option<GitRemote>,
    is_shallow_boundary: bool,
    file_filter: Option<RepoPath>,
    reveal_file: Option<RepoPath>,
    files: Entity<CommitFiles>,
    _load_diff_task: Task<Result<()>>,
}

#[derive(Default)]
struct CommitFiles {
    entries: BTreeMap<Arc<RelPath>, Arc<CommitFileDiff>>,
    loaded: bool,
}

struct CommitFileDiff {
    buffer_id: BufferId,
    hunk_ranges: Vec<Range<language::Point>>,
    is_binary: bool,
    min_full_context_lines: u32,
}

impl CommitFileDiff {
    fn can_expand(&self, context_lines: u32) -> bool {
        !self.is_binary && context_lines < self.min_full_context_lines
    }

    fn has_expanded_excerpts(&self, snapshot: &MultiBufferSnapshot, context_lines: u32) -> bool {
        snapshot
            .path_for_buffer(self.buffer_id)
            .is_some_and(|path| {
                snapshot.has_expanded_excerpts_for_path(
                    path,
                    self.buffer_id,
                    self.hunk_ranges.iter().cloned(),
                    context_lines,
                )
            })
    }

    fn shows_full_file(&self, snapshot: &MultiBufferSnapshot) -> bool {
        let Some(buffer) = snapshot.buffer_for_id(self.buffer_id) else {
            return false;
        };
        let mut excerpts = snapshot.excerpts_for_buffer(self.buffer_id);
        excerpts.next().is_some_and(|excerpt| {
            excerpt.context.to_point(buffer) == (language::Point::zero()..buffer.max_point())
        }) && excerpts.next().is_none()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FilePresentation {
    Collapsed,
    Changes,
    Full,
}

struct FileViewport {
    buffer_id: BufferId,
    text_anchor: Option<Anchor>,
    offset: gpui::Point<f64>,
}

#[derive(Clone, Copy, Default)]
struct FilePresentationState {
    selected: Option<FilePresentation>,
    can_collapse: bool,
    can_open_files: bool,
}

pub(crate) struct GitBlob {
    pub(crate) path: RepoPath,
    pub(crate) worktree_id: WorktreeId,
    pub(crate) is_deleted: bool,
    pub(crate) is_binary: bool,
    pub(crate) display_name: String,
}

pub(crate) fn worktree_id_for_repo_path(
    repository: &Repository,
    project: &Project,
    path: &RepoPath,
    cx: &App,
) -> Option<WorktreeId> {
    repository
        .repo_path_to_project_path(path, cx)
        .map(|project_path| project_path.worktree_id)
        .or_else(|| {
            let (worktree, _) = project.find_worktree(&repository.work_directory_abs_path, cx)?;
            Some(worktree.read(cx).id())
        })
        .or_else(|| {
            project
                .worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id())
        })
}

struct CommitDiffAddon {
    file_statuses: HashMap<language::BufferId, FileStatus>,
    commit_view: WeakEntity<CommitView>,
}

impl Addon for CommitDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn override_status_for_buffer_id(
        &self,
        buffer_id: language::BufferId,
        _cx: &App,
    ) -> Option<FileStatus> {
        self.file_statuses.get(&buffer_id).copied()
    }

    fn always_show_open_file_button(&self) -> bool {
        true
    }

    fn render_buffer_header_actions(
        &self,
        path: &PathKey,
        _: &ExcerptBoundaryInfo,
        _: &language::BufferSnapshot,
        _: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let view = self.commit_view.upgrade()?;
        let file_path = path.path.clone();
        let view_ref = view.read(cx);
        let files = view_ref.files.read(cx);
        if !files.loaded {
            return None;
        }
        let file = files.entries.get(&file_path)?;
        let multibuffer = view_ref.multibuffer.read(cx);
        let context_lines = multibuffer_context_lines(cx);
        let snapshot = multibuffer.snapshot(cx);
        if !file.can_expand(context_lines) {
            return None;
        }
        let collapsed = view_ref
            .editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .is_buffer_folded(file.buffer_id, cx);
        let (mode, icon, tooltip) = if !collapsed && file.shows_full_file(&snapshot) {
            (
                FilePresentation::Changes,
                IconName::ChevronDownUp,
                "Show Changes Only",
            )
        } else {
            (
                FilePresentation::Full,
                IconName::ChevronUpDown,
                "Show Full File",
            )
        };
        Some(
            div()
                .debug_selector(|| format!("commit-file-presentation-{}", file_path.as_unix_str()))
                .child(
                    IconButton::new("commit-file-presentation", icon)
                        .icon_size(IconSize::Small)
                        .aria_label(tooltip)
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(move |_, window, cx| {
                            view.update(cx, |view, cx| {
                                view.set_file_presentation(Some(&file_path), mode, window, cx)
                            });
                        }),
                )
                .into_any_element(),
        )
    }

    fn extend_buffer_header_context_menu(
        &self,
        menu: ContextMenu,
        buffer: &language::BufferSnapshot,
        _window: &mut Window,
        cx: &mut App,
    ) -> ContextMenu {
        let file_to_open = buffer.file().and_then(|file| {
            let commit_view = self.commit_view.upgrade()?;
            let commit_view = commit_view.read(cx);
            let project_path = commit_view
                .repository
                .read(cx)
                .repo_path_to_project_path(&RepoPath::from_rel_path(file.path()), cx)?;
            let exists_at_head = commit_view
                .workspace
                .upgrade()?
                .read(cx)
                .project()
                .read(cx)
                .entry_for_path(&project_path, cx)
                .is_some();
            exists_at_head.then(|| file.clone())
        });

        menu.when_some(file_to_open, |menu, file| {
            let commit_view = self.commit_view.clone();
            menu.entry(
                "Open File in Project",
                Some(Box::new(OpenFileAtHead)),
                move |window, cx| {
                    commit_view
                        .update(cx, |view, cx| view.open_file_at_head(&file, window, cx))
                        .log_err();
                },
            )
        })
    }
}

const FILE_NAMESPACE_SORT_PREFIX: u64 = 1;

#[derive(Clone, Default)]
pub struct CommitViewOptions {
    /// Compares this revision directly with the commit instead of its first parent.
    pub base: Option<Oid>,
    /// The zero-based stash index when displaying a stash instead of a regular
    /// commit.
    pub stash: Option<usize>,
    /// Restricts the displayed diff to this repository-relative file path.
    /// When absent, all files in the commit are displayed.
    pub file_filter: Option<RepoPath>,
    /// Loads this repository-relative file first, places the cursor at its
    /// first excerpt, and reveals its header at the top of the viewport.
    /// Other files remain visible in their normal order, subject to
    /// `file_filter`.
    /// If the file is absent from the displayed diff, normal loading is
    /// unchanged.
    pub reveal_file: Option<RepoPath>,
}

impl CommitView {
    pub fn open(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::open_with_options(commit_sha, repo, workspace, options, false, window, cx)
    }

    pub(crate) fn commit_sha(&self) -> &SharedString {
        &self.commit.sha
    }

    pub(crate) fn repository(&self) -> &Entity<Repository> {
        &self.repository
    }

    #[cfg(test)]
    pub(crate) fn file_filter(&self) -> Option<&RepoPath> {
        self.file_filter.as_ref()
    }

    fn open_with_options(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        ignore_shallow_boundary: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let commit_diff = repo
            .update(cx, |repo, cx| {
                repo.load_commit_diff_with_base(
                    commit_sha.clone(),
                    options.base,
                    ignore_shallow_boundary,
                    cx,
                )
            })
            .ok();
        let commit_details = repo
            .update(cx, |repo, cx| repo.show_commit(commit_sha.clone(), cx))
            .ok();

        let notification_workspace = workspace.clone();
        window
            .spawn(cx, async move |cx| {
                let commit_diff = commit_diff.context("Git repository was closed")?;
                let commit_details = commit_details.context("Git repository was closed")?;
                let (commit_diff, commit_details) = futures::join!(commit_diff, commit_details);
                let mut commit_diff = commit_diff?;
                let commit_details = commit_details?;

                // Filter to specific file if requested
                if let Some(ref filter_path) = options.file_filter {
                    commit_diff.files.retain(|f| &f.path == filter_path);
                }

                let repo = repo.upgrade().context("Git repository was closed")?;

                workspace.update_in(cx, |workspace, window, cx| {
                    let comparison_base = options.base;
                    let project = workspace.project();
                    let workspace_entity = cx.entity();
                    let commit_view = cx.new(|cx| {
                        CommitView::new(
                            commit_details,
                            commit_diff,
                            repo,
                            project.clone(),
                            workspace_entity,
                            options,
                            window,
                            cx,
                        )
                    });

                    // A dock panel can initiate the request, but the commit view belongs in the center.
                    let pane = workspace.active_pane();
                    pane.update(cx, |pane, cx| {
                        let existing = pane.items().enumerate().find_map(|(index, item)| {
                            let view = item.downcast::<CommitView>()?;
                            let view_state = view.read(cx);
                            (view_state.commit.sha == commit_sha
                                && view_state.base == comparison_base)
                                .then(|| (index, view.entity_id()))
                        });
                        if let Some((ix, existing_item_id)) = existing {
                            pane.remove_item(existing_item_id, false, false, window, cx);
                            pane.add_item(Box::new(commit_view), true, true, Some(ix), window, cx);
                        } else {
                            pane.add_item(Box::new(commit_view), true, true, None, window, cx);
                        }
                    })
                })
            })
            .detach_and_notify_err(notification_workspace, window, cx);
    }

    fn new(
        commit: CommitDetails,
        commit_diff: CommitDiff,
        repository: Entity<Repository>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let CommitViewOptions {
            base,
            stash,
            file_filter,
            reveal_file,
        } = options;
        let language_registry = project.read(cx).languages().clone();
        let file_data = cx.new(|_| CommitFiles::default());
        let is_shallow_boundary = commit_diff.is_shallow_boundary;
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });

        let description = Self::new_description(&commit, language_registry.clone(), cx);

        let editor = cx.new(|cx| {
            let mut editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace.clone(),
                window,
                cx,
            );
            editor.hide_default_diff_controls();
            editor.enable_excerpt_gap_double_click(cx);
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);

            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_show_bookmarks(false, cx);
                editor.set_show_breakpoints(false, cx);
                editor.set_show_diff_review_button(true, cx);
            });

            editor
        });
        let commit_sha = Arc::<str>::from(commit.sha.as_ref());

        let repository_clone = repository.clone();
        let project_clone = project.clone();
        let reveal_file_clone = reveal_file.clone();
        let mut files = commit_diff.files;
        let commit_view_settings = EditorSettings::get_global(cx).commit_view;
        // A view filtered to a single file is opened to look at that file, so keep it expanded.
        let collapse_files = !commit_view_settings.expand_files && file_filter.is_none();

        let load_diff_task = cx.spawn_in(window, async move |this, cx| {
            let mut file_statuses: HashMap<language::BufferId, FileStatus> = HashMap::default();

            // In case there's a file we should scroll to, i.e.,
            // `CommitViewOptions::reveal_file` is set, we'll append that file
            // first and immediately set the scroll anchor to its buffer
            // header.
            let target_file = reveal_file_clone
                .as_ref()
                .and_then(|target_path| files.iter().position(|file| &file.path == target_path))
                .map(|index| files.remove(index));

            if let Some(file) = target_file {
                let is_binary = file.is_binary;
                let (buffer_id, file_status) = Self::append_commit_file(
                    &this,
                    file,
                    &repository_clone,
                    &project_clone,
                    &commit_sha,
                    &language_registry,
                    // We'll only want to collapse the target file if it is a
                    // binary file, otherwise we'll always want it expanded,
                    // regardless of the `CommitView` settings.
                    is_binary,
                    cx,
                )
                .await?;

                file_statuses.insert(buffer_id, file_status);

                // Establish the scroll anchor before inserting files that may
                // end up being sorted before it.
                this.update_in(cx, |this, window, cx| {
                    this.reveal_first_file(buffer_id, window, cx);
                })?;
            }

            for file in files {
                let is_binary = file.is_binary;
                let (buffer_id, file_status) = Self::append_commit_file(
                    &this,
                    file,
                    &repository_clone,
                    &project_clone,
                    &commit_sha,
                    &language_registry,
                    is_binary || collapse_files,
                    cx,
                )
                .await?;

                file_statuses.insert(buffer_id, file_status);
            }

            this.update_in(cx, |this, _window, cx| {
                this.files.update(cx, |files, cx| {
                    files.loaded = true;
                    cx.notify();
                });
                let commit_view = cx.weak_entity();

                this.editor.update(cx, |editor, cx| {
                    editor.rhs_editor().update(cx, |editor, cx| {
                        editor.register_addon(CommitDiffAddon {
                            file_statuses,
                            commit_view,
                        });
                        cx.notify();
                    });
                });
                cx.notify();
            })?;

            anyhow::Ok(())
        });

        let snapshot = repository.read(cx).snapshot();
        let remote_url = snapshot
            .remote_upstream_url
            .as_ref()
            .or(snapshot.remote_origin_url.as_ref());

        let remote = remote_url.and_then(|url| {
            let provider_registry = GitHostingProviderRegistry::default_global(cx);
            parse_git_remote_url(provider_registry, url).map(|(host, parsed)| GitRemote {
                host,
                owner: parsed.owner.into(),
                repo: parsed.repo.into(),
            })
        });

        Self {
            commit,
            base,
            editor,
            description,
            message_expanded: commit_view_settings.expand_description,
            multibuffer,
            stash,
            repository,
            project,
            workspace: workspace.downgrade(),
            remote,
            is_shallow_boundary,
            file_filter,
            reveal_file,
            files: file_data,
            _load_diff_task: load_diff_task,
        }
    }

    async fn append_commit_file(
        commit_view: &WeakEntity<Self>,
        file: CommitFile,
        repository: &Entity<Repository>,
        project: &Entity<Project>,
        commit_sha: &str,
        language_registry: &Arc<LanguageRegistry>,
        fold: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<(BufferId, FileStatus)> {
        let is_created = file.old_text.is_none();
        let is_deleted = file.new_text.is_none();
        let is_binary = file.is_binary;
        let raw_old_text = file.old_text;
        let raw_new_text = file.new_text.unwrap_or_default();
        let old_text = if is_binary { None } else { raw_old_text };
        let new_text = if is_binary {
            "(binary file not shown)".to_string()
        } else {
            raw_new_text
        };

        let worktree_id = repository
            .read_with(cx, |repository, cx| {
                worktree_id_for_repo_path(repository, project.read(cx), &file.path, cx)
            })
            .context("project has no worktrees")?;

        let short_sha = commit_sha
            .get(0..git::SHORT_SHA_LENGTH)
            .unwrap_or(&commit_sha);
        let file_name = file
            .path
            .file_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| file.path.display(PathStyle::local()).to_string());
        let display_name = format!("{short_sha} - {file_name}");
        let file = Arc::new(GitBlob {
            path: file.path.clone(),
            is_deleted,
            is_binary,
            worktree_id,
            display_name,
        }) as Arc<dyn language::File>;

        let buffer = build_buffer(new_text, file, language_registry, cx).await?;
        let buffer_id = cx.update(|_window, cx| buffer.read(cx).remote_id())?;

        let status_code = match (is_created, is_deleted) {
            (true, _) => StatusCode::Added,
            (_, true) => StatusCode::Deleted,
            (_, _) => StatusCode::Modified,
        };
        let file_status = FileStatus::Tracked(TrackedStatus {
            index_status: status_code,
            worktree_status: StatusCode::Unmodified,
        });

        let buffer_diff = if is_binary {
            cx.update(|_window, cx| {
                let snapshot = buffer.read(cx).snapshot();

                cx.new(|cx| {
                    BufferDiff::new_unchanged(
                        &snapshot,
                        snapshot.language().cloned(),
                        Some(language_registry.clone()),
                        cx,
                    )
                })
            })?
        } else {
            build_buffer_diff(old_text, &buffer, language_registry, cx).await?
        };

        let (excerpt_ranges, path) = cx.update(|_window, cx| {
            let snapshot = buffer.read(cx).snapshot();
            let path = PathKey::with_sort_prefix(
                FILE_NAMESPACE_SORT_PREFIX,
                snapshot.file().unwrap().path().clone(),
            );

            let ranges = if is_binary {
                vec![language::Point::zero()..snapshot.max_point()]
            } else {
                let diff_snapshot = buffer_diff.read(cx).snapshot(cx);
                let mut hunks = diff_snapshot.hunks(&snapshot).peekable();

                if hunks.peek().is_none() {
                    vec![language::Point::zero()..snapshot.max_point()]
                } else {
                    hunks
                        .map(|hunk| hunk.buffer_range.to_point(&snapshot))
                        .collect::<Vec<_>>()
                }
            };

            (ranges, path)
        })?;

        // Batch the insertion of excerpts and yield between batches, to avoid
        // blocking the main thread when a single file has many hunks.
        const EXCERPT_BATCH_SIZE: usize = 10;
        let total = excerpt_ranges.len();
        let mut batch_end = 0;
        while batch_end < total {
            let is_first_batch = batch_end == 0;
            batch_end = (batch_end + EXCERPT_BATCH_SIZE).min(total);
            let ranges = excerpt_ranges[..batch_end].to_vec();
            commit_view.update_in(cx, |commit_view, window, cx| {
                commit_view.editor.update(cx, |editor, cx| {
                    editor.update_excerpts_for_path(
                        path.clone(),
                        buffer.clone(),
                        ranges,
                        multibuffer_context_lines(cx),
                        buffer_diff.clone(),
                        cx,
                    );

                    if is_first_batch && editor.diff_view_style() == DiffViewStyle::Split {
                        editor.split(window, cx);
                    }

                    if is_first_batch && fold {
                        editor.rhs_editor().update(cx, |editor, cx| {
                            editor.fold_buffer(buffer_id, cx);
                        });
                    }
                });
            })?;
            if batch_end < total {
                yield_now().await;
            }
        }

        commit_view.update_in(cx, |view, _, cx| {
            let max_row = buffer.read(cx).snapshot().max_point().row;
            let mut previous_end = None::<u32>;
            let mut min_full_context_lines = 0;
            for hunk in &excerpt_ranges {
                let context_needed = previous_end.map_or(hunk.start.row, |end| {
                    // Internal gaps get context from both neighboring hunks.
                    hunk.start
                        .row
                        .saturating_sub(end.saturating_add(1))
                        .div_ceil(2)
                });
                min_full_context_lines = min_full_context_lines.max(context_needed);
                previous_end = Some(previous_end.map_or(hunk.end.row, |end| end.max(hunk.end.row)));
            }
            min_full_context_lines =
                min_full_context_lines.max(max_row.saturating_sub(previous_end.unwrap_or(max_row)));
            if is_created || is_deleted {
                min_full_context_lines = 0;
            }
            view.files.update(cx, |files, _| {
                files.entries.insert(
                    path.path,
                    Arc::new(CommitFileDiff {
                        buffer_id,
                        hunk_ranges: excerpt_ranges,
                        is_binary,
                        min_full_context_lines,
                    }),
                );
            });
        })?;
        Ok((buffer_id, file_status))
    }

    fn file_at_scroll_row(snapshot: &DisplaySnapshot, row: f64) -> Option<BufferId> {
        let row = row.min(snapshot.max_point().row().as_f64());
        let display_row = DisplayRow(row as u32);
        snapshot
            .blocks_in_range(display_row..display_row.next_row())
            .find_map(|(_, block)| match block {
                Block::FoldedBuffer { first_excerpt, .. } => Some(first_excerpt.buffer_id()),
                Block::BufferHeader { excerpt, .. } => Some(excerpt.buffer_id()),
                _ => None,
            })
            .or_else(|| {
                snapshot
                    .sticky_header_excerpt(row)
                    .map(|header| header.excerpt.buffer_id())
            })
    }

    fn file_header(
        snapshot: &DisplaySnapshot,
        buffer_id: BufferId,
    ) -> Option<(DisplayRow, Anchor)> {
        snapshot
            .blocks_in_range(DisplayRow(0)..snapshot.max_point().row().next_row())
            .find_map(|(row, block)| match block {
                Block::BufferHeader { excerpt, .. } if excerpt.buffer_id() == buffer_id => {
                    Some((row, excerpt.start_anchor))
                }
                Block::FoldedBuffer { first_excerpt, .. }
                    if first_excerpt.buffer_id() == buffer_id =>
                {
                    Some((row, first_excerpt.start_anchor))
                }
                _ => None,
            })
    }

    fn adjacent_files(
        files: &Entity<CommitFiles>,
        editor: &Entity<SplittableEditor>,
        cx: &mut App,
    ) -> (Option<BufferId>, Option<BufferId>) {
        let rhs = editor.read(cx).rhs_editor().clone();
        let metadata_rows = editor.read(cx).scrollable_header_rows();
        let (snapshot, scroll_row, visible_lines) = rhs.update(cx, |editor, cx| {
            (
                editor.display_snapshot(cx),
                editor.scroll_position(cx).y,
                editor.visible_line_count(),
            )
        });
        let files = &files.read(cx).entries;
        let first_file = files.first_key_value();
        let visible_first_file = || {
            first_file.filter(|_| {
                visible_lines.is_none_or(|lines| scroll_row + lines > f64::from(metadata_rows))
            })
        };
        let current = Self::file_at_scroll_row(&snapshot, scroll_row)
            .and_then(|id| snapshot.buffer_snapshot().buffer_for_id(id))
            .and_then(|buffer| buffer.file())
            .and_then(|file| files.get_key_value(file.path()))
            .or_else(visible_first_file);
        let Some((current_path, _)) = current else {
            return (None, first_file.map(|(_, file)| file.buffer_id));
        };
        let previous = files.range(..current_path.clone()).next_back();
        let next = files
            .range((
                std::ops::Bound::Excluded(current_path.clone()),
                std::ops::Bound::Unbounded,
            ))
            .next();
        (
            previous.map(|(_, file)| file.buffer_id),
            next.map(|(_, file)| file.buffer_id),
        )
    }

    fn navigate_to_file(
        &mut self,
        buffer_id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rhs = self.editor.read(cx).rhs_editor().clone();
        rhs.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let Some((row, anchor)) = Self::file_header(&snapshot, buffer_id) else {
                return;
            };
            let x = editor.scroll_position(cx).x;
            editor.set_scroll_anchor(
                ScrollAnchor {
                    anchor,
                    offset: gpui::point(
                        x,
                        row.as_f64() - anchor.to_display_point(&snapshot).row().as_f64(),
                    ),
                },
                window,
                cx,
            );
        });
    }

    fn file_presentation_state(&self, cx: &App) -> FilePresentationState {
        let files = self.files.read(cx);
        if !files.loaded || files.entries.is_empty() {
            return FilePresentationState::default();
        }
        let rhs = self.editor.read(cx).rhs_editor().read(cx);
        let multibuffer = self.multibuffer.read(cx);
        let snapshot = multibuffer.snapshot(cx);
        let context_lines = multibuffer_context_lines(cx);
        let mut state = FilePresentationState {
            can_collapse: true,
            ..Default::default()
        };
        let mut all_collapsed = true;
        let mut all_changes = true;
        let mut all_full = true;
        for file in files.entries.values() {
            let collapsed = rhs.is_buffer_folded(file.buffer_id, cx);
            all_collapsed &= collapsed;
            if file.is_binary {
                all_changes &= collapsed;
                all_full &= collapsed;
                continue;
            }
            state.can_open_files = true;
            if collapsed {
                all_changes = false;
                all_full = false;
            }
            if file.can_expand(context_lines) {
                all_changes &= !file.has_expanded_excerpts(&snapshot, context_lines);
                all_full &= file.shows_full_file(&snapshot);
            }
        }
        state.selected = if all_collapsed {
            Some(FilePresentation::Collapsed)
        } else if all_changes && state.can_open_files {
            Some(FilePresentation::Changes)
        } else if all_full && state.can_open_files {
            Some(FilePresentation::Full)
        } else {
            None
        };
        state
    }

    fn set_file_presentation(
        &mut self,
        path: Option<&Arc<RelPath>>,
        presentation: FilePresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let files = self.files.read(cx);
        if !files.loaded {
            return;
        }
        let targets: Vec<_> = if let Some(path) = path {
            files
                .entries
                .get_key_value(path)
                .into_iter()
                .map(|(path, file)| (path.clone(), file.clone()))
                .collect()
        } else {
            files
                .entries
                .iter()
                .map(|(path, file)| (path.clone(), file.clone()))
                .collect()
        };

        let rhs = self.editor.read(cx).rhs_editor().clone();
        let viewport = rhs.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let position = editor.scroll_position(cx);
            let buffer_id = Self::file_at_scroll_row(&snapshot, position.y)?;
            let display_row = DisplayRow(position.y as u32);
            let is_header = snapshot
                .blocks_in_range(display_row..display_row.next_row())
                .any(|(_, block)| block.is_buffer_header());
            let text_anchor = (!is_header)
                .then(|| {
                    snapshot
                        .buffer_snapshot()
                        .anchor_before(DisplayPoint::new(display_row, 0).to_point(&snapshot))
                })
                .filter(|anchor| anchor.buffer_id() == Some(buffer_id));
            let offset = gpui::point(
                position.x,
                text_anchor.map_or(0., |anchor| {
                    position.y - anchor.to_display_point(&snapshot).row().as_f64()
                }),
            );
            Some(FileViewport {
                buffer_id,
                text_anchor,
                offset,
            })
        });

        if presentation == FilePresentation::Collapsed {
            rhs.update(cx, |editor, cx| {
                editor.fold_buffers(targets.iter().map(|(_, file)| file.buffer_id), cx);
            });
        } else {
            let context_lines = multibuffer_context_lines(cx);
            self.editor.update(cx, |editor, cx| {
                let multibuffer = self.multibuffer.read(cx);
                let snapshot = multibuffer.snapshot(cx);
                let updates: Vec<_> = targets
                    .iter()
                    .filter_map(|(path, file)| {
                        if file.is_binary {
                            return None;
                        }
                        let path =
                            PathKey::with_sort_prefix(FILE_NAMESPACE_SORT_PREFIX, path.clone());
                        let needs_update = match presentation {
                            FilePresentation::Changes => {
                                file.has_expanded_excerpts(&snapshot, context_lines)
                            }
                            FilePresentation::Full => !file.shows_full_file(&snapshot),
                            FilePresentation::Collapsed => false,
                        };
                        needs_update.then_some(())?;
                        Some((
                            path,
                            file,
                            multibuffer.buffer(file.buffer_id)?,
                            multibuffer.diff_for(file.buffer_id)?,
                        ))
                    })
                    .collect();
                for (path, file, buffer, diff) in updates {
                    if presentation == FilePresentation::Full {
                        if let Some(primary_range) = file.hunk_ranges.first() {
                            editor.show_full_file_for_path(
                                path,
                                buffer,
                                primary_range.clone(),
                                diff,
                                cx,
                            );
                        }
                    } else {
                        editor.set_excerpts_for_path(
                            path,
                            buffer,
                            file.hunk_ranges.iter().cloned(),
                            context_lines,
                            diff,
                            cx,
                        );
                    }
                }
            });
            rhs.update(cx, |editor, cx| {
                editor.unfold_buffers(
                    targets
                        .iter()
                        .filter(|(_, file)| !file.is_binary)
                        .map(|(_, file)| file.buffer_id),
                    cx,
                );
                editor.fold_buffers(
                    targets
                        .iter()
                        .filter(|(_, file)| file.is_binary)
                        .map(|(_, file)| file.buffer_id),
                    cx,
                );
            });
        }

        if let Some(viewport) = viewport {
            let file = targets
                .iter()
                .find(|(_, file)| file.buffer_id == viewport.buffer_id);
            rhs.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let multibuffer = snapshot.buffer_snapshot();
                let restored = viewport.text_anchor.and_then(|anchor| {
                    if editor.is_buffer_folded(viewport.buffer_id, cx) {
                        return None;
                    }
                    let anchor = anchor.raw_text_anchor()?;
                    if let Some(anchor) = multibuffer.anchor_in_excerpt(anchor) {
                        return Some((anchor, viewport.offset.y));
                    }
                    let (_, file) = file?;
                    let buffer = multibuffer.buffer_for_id(viewport.buffer_id)?;
                    let row = language::ToPoint::to_point(&anchor, buffer).row;
                    let hunk = file.hunk_ranges.iter().min_by_key(|hunk| {
                        row.saturating_sub(hunk.end.row)
                            .max(hunk.start.row.saturating_sub(row))
                    })?;
                    multibuffer
                        .anchor_in_buffer(buffer.anchor_before(hunk.start))
                        .map(|anchor| (anchor, -f64::from(snapshot.buffer_header_height())))
                });
                if let Some((anchor, offset_y)) = restored.or_else(|| {
                    let (row, anchor) = Self::file_header(&snapshot, viewport.buffer_id)?;
                    Some((
                        anchor,
                        row.as_f64() - anchor.to_display_point(&snapshot).row().as_f64(),
                    ))
                }) {
                    editor.set_scroll_anchor(
                        ScrollAnchor {
                            anchor,
                            offset: gpui::point(viewport.offset.x, offset_y),
                        },
                        window,
                        cx,
                    );
                }
            });
        }
    }

    /// Positions the file's header at the top of the viewport and places the cursor
    /// at the start of its first excerpt, without adding a navigation history entry.
    ///
    /// The buffer must be the first file inserted into the view, with its header
    /// immediately after the commit metadata. Call this before appending
    /// other files so the scroll anchor preserves its position as they are inserted.
    fn reveal_first_file(
        &mut self,
        buffer_id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let metadata_rows = editor.scrollable_header_rows();
            editor.rhs_editor().update(cx, |editor, cx| {
                let display_snapshot = editor.display_snapshot(cx);
                let header_height = display_snapshot.buffer_header_height();

                let header = display_snapshot
                    .blocks_in_range(
                        DisplayRow(metadata_rows)..DisplayRow(metadata_rows + header_height),
                    )
                    .find_map(|(row, block)| match block {
                        Block::BufferHeader { excerpt, .. } if excerpt.buffer_id() == buffer_id => {
                            Some((row, excerpt.start_anchor))
                        }
                        Block::FoldedBuffer { first_excerpt, .. }
                            if first_excerpt.buffer_id() == buffer_id =>
                        {
                            Some((row, first_excerpt.start_anchor))
                        }
                        _ => None,
                    });

                if let Some((header_row, anchor)) = header {
                    editor.change_selections(
                        SelectionEffects::no_scroll().nav_history(false),
                        window,
                        cx,
                        |selections| selections.select_ranges([anchor..anchor]),
                    );

                    // The excerpt's anchor points to its first text line, below the file header.
                    // Scrolling to that anchor alone would leave the header above the viewport.
                    //
                    // As such, we use the difference between the header and text display rows as an
                    // offset so the viewport starts at the header while following the text anchor
                    // as other files might be inserted before it.
                    let anchor_row = anchor.to_display_point(&display_snapshot).row().as_f64();
                    let offset = gpui::point(0.0, header_row.as_f64() - anchor_row);

                    editor.set_scroll_anchor(ScrollAnchor { offset, anchor }, window, cx);
                }
            });
        });
    }

    fn render_shallow_boundary_notice(&self, cx: &App) -> impl IntoElement {
        let commit_sha = self.commit.sha.to_string();
        let repository = self.repository.clone();
        let workspace = self.workspace.clone();
        let stash = self.stash;
        let file_filter = self.file_filter.clone();
        let reveal_file = self.reveal_file.clone();
        let unshallow_state = self.repository.read(cx).unshallow_state();
        let can_fetch = !self.project.read(cx).is_via_collab()
            && unshallow_state != UnshallowState::Unshallowed;
        let fetch_in_flight = unshallow_state == UnshallowState::InProgress;
        v_flex()
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Label::new("This commit is at the boundary of a shallow clone.")
                    .color(Color::Muted),
            )
            .child(
                Label::new(
                    "Its parent history was not fetched, so the changes it introduced cannot be shown.",
                )
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(can_fetch, |this| {
                        let commit_sha = commit_sha.clone();
                        let repository = repository.clone();
                        let workspace = workspace.clone();
                        let file_filter = file_filter.clone();
                        let reveal_file = reveal_file.clone();
                        this.child(
                            Button::new(
                                "fetch-unshallow",
                                if fetch_in_flight {
                                    "Fetching…"
                                } else {
                                    "Fetch Missing History"
                                },
                            )
                                .style(ButtonStyle::Filled)
                                .disabled(fetch_in_flight)
                                .tooltip(Tooltip::text(
                                    "Run `git fetch --unshallow` to download the full history, then show this commit's changes.",
                                ))
                                .on_click(move |_, window, cx| {
                                    let fetch = crate::commit_tooltip::fetch_unshallow(
                                        repository.clone(),
                                        workspace.clone(),
                                        window,
                                        cx,
                                    );
                                    let commit_sha = commit_sha.clone();
                                    let repository = repository.downgrade();
                                    let workspace = workspace.clone();
                                    let file_filter = file_filter.clone();
                                    let reveal_file = reveal_file.clone();
                                    window
                                        .spawn(cx, async move |cx| {
                                            fetch.await?;
                                            cx.update(|window, cx| {
                                                Self::open_with_options(
                                                    commit_sha,
                                                    repository,
                                                    workspace,
                                                    CommitViewOptions {
                                                        stash,
                                                        file_filter,
                                                        reveal_file,
                                                        ..Default::default()
                                                    },
                                                    false,
                                                    window,
                                                    cx,
                                                )
                                            })
                                        })
                                        .detach_and_log_err(cx);
                                }),
                        )
                    })
                    .child(
                        Button::new(
                            "load-shallow-snapshot",
                            if file_filter.is_some() {
                                "Load File Snapshot"
                            } else {
                                "Load Full Snapshot"
                            },
                        )
                            .style(ButtonStyle::Outlined)
                            .tooltip(Tooltip::text(if file_filter.is_some() {
                                "Show this file's full contents at this commit as added."
                            } else {
                                "Show every file at this commit as added. This can be slow in large repositories."
                            }))
                            .on_click(move |_, window, cx| {
                                Self::open_with_options(
                                    commit_sha.clone(),
                                    repository.downgrade(),
                                    workspace.clone(),
                                    CommitViewOptions {
                                        stash,
                                        file_filter: file_filter.clone(),
                                        reveal_file: reveal_file.clone(),
                                        ..Default::default()
                                    },
                                    true,
                                    window,
                                    cx,
                                );
                            }),
                    ),
            )
    }

    fn calculate_changed_lines(&self, cx: &App) -> (u32, u32) {
        self.multibuffer.read(cx).snapshot(cx).total_changed_lines()
    }

    fn open_file_at_head(
        &mut self,
        file: &Arc<dyn language::File>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rel_path = file.path().clone();
        let worktree_id = file.worktree_id(cx);
        let repo_path = RepoPath::from_rel_path(&rel_path);
        let project_path = self
            .repository
            .read(cx)
            .repo_path_to_project_path(&repo_path, cx)
            .unwrap_or(project::ProjectPath {
                worktree_id,
                path: rel_path,
            });

        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_path_preview(project_path, None, false, false, true, window, cx)
                    .detach_and_log_err(cx);
            })
            .log_err();
    }

    fn open_file_at_head_action(
        &mut self,
        _: &OpenFileAtHead,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self
            .editor
            .read(cx)
            .focused_editor()
            .read(cx)
            .active_buffer(cx)
            .and_then(|buffer| buffer.read(cx).file().cloned())
        else {
            return;
        };
        self.open_file_at_head(&file, window, cx);
    }

    fn new_description(
        commit: &CommitDetails,
        languages: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Markdown>> {
        let (_, description) = commit.message.trim().split_once('\n')?;
        let description = description.trim();
        if description.is_empty() {
            return None;
        }
        Some(cx.new(|cx| Markdown::new(description.to_owned().into(), Some(languages), None, cx)))
    }

    fn toggle_description(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.message_expanded = !self.message_expanded;
        if self.message_expanded {
            let editor = self.editor.read(cx).rhs_editor().clone();
            editor.update(cx, |editor, cx| {
                let offset = editor.scroll_position(cx);
                // A text anchor would move below the description when its rows are inserted.
                editor.set_scroll_anchor(
                    ScrollAnchor {
                        anchor: Anchor::Min,
                        offset: gpui::point(offset.x, 0.),
                    },
                    window,
                    cx,
                );
            });
        }
        cx.notify();
    }

    fn render_commit_summary(
        &self,
        commit_view: &Entity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let commit = &self.commit;
        let subject: SharedString = commit
            .message
            .trim()
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
            .into();
        let author_name = commit.author_name.clone();
        let author_email = commit.author_email.clone();
        let commit_sha = commit.sha.clone();
        let short_sha = commit_sha.get(..7).unwrap_or(&commit_sha).to_owned();
        let commit_date = time::OffsetDateTime::from_unix_timestamp(commit.commit_timestamp)
            .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let date = crate::git_timestamp::format_git_timestamp(
            commit_date,
            time_format::TimestampFormat::MediumAbsolute,
            cx,
        );
        let avatar = CommitAvatar::new(
            &commit.sha,
            Some(author_email.clone()),
            self.remote.as_ref(),
        )
        .size(rems_from_px(28_f32))
        .render(window, cx);

        h_flex()
            .debug_selector(|| "commit-summary".into())
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(div().flex_none().child(avatar))
            .child(
                v_flex()
                    .min_w_0()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .id("commit-subject")
                                    .min_w_0()
                                    .tooltip(Tooltip::text(subject.clone()))
                                    .child(
                                        Label::new(subject)
                                            .single_line()
                                            .truncate()
                                            .weight(gpui::FontWeight::SEMIBOLD),
                                    ),
                            )
                            .when(self.description.is_some(), |this| {
                                let commit_view = commit_view.downgrade();
                                let tooltip = if self.message_expanded {
                                    "Fold Commit Description"
                                } else {
                                    "Expand Commit Description"
                                };
                                this.child(
                                    div()
                                        .debug_selector(|| "commit-description-disclosure".into())
                                        .flex_none()
                                        .child(
                                            Disclosure::new(
                                                "commit-description-disclosure",
                                                self.message_expanded,
                                            )
                                            .tooltip(Tooltip::text(tooltip))
                                            .on_click(
                                                move |_, window, cx| {
                                                    commit_view
                                                        .update(cx, |view, cx| {
                                                            view.toggle_description(window, cx)
                                                        })
                                                        .log_err();
                                                },
                                            ),
                                        ),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .id("commit-author")
                                    .min_w_0()
                                    .when(!author_email.is_empty(), |this| {
                                        this.tooltip(Tooltip::text(author_email))
                                    })
                                    .child(
                                        Label::new(author_name)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .single_line()
                                            .truncate(),
                                    ),
                            )
                            .child(Label::new("•").size(LabelSize::Small).color(Color::Muted))
                            .child(
                                div().min_w_0().child(
                                    Label::new(date)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .single_line()
                                        .truncate(),
                                ),
                            )
                            .when(self.stash.is_none(), |this| {
                                this.child(
                                    h_flex()
                                        .flex_none()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .id("commit-short-sha")
                                                .tooltip(Tooltip::text(commit_sha.clone()))
                                                .child(
                                                    Label::new(short_sha)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .debug_selector(|| "commit-copy-sha".into())
                                                .child(
                                                    CopyButton::new("commit-copy-sha", commit_sha)
                                                        .tooltip_label("Copy Commit SHA"),
                                                ),
                                        ),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_commit_description(&self, window: &mut Window, cx: &App) -> Option<impl IntoElement> {
        let description = self
            .description
            .as_ref()
            .filter(|_| self.message_expanded)?;
        let markdown_style = MarkdownStyle {
            soft_break_as_hard_break: true,
            ..hover_markdown_style(window, cx)
        };
        Some(
            div()
                .id("commit-description")
                .debug_selector(|| "commit-description".into())
                .w_full()
                .px_3()
                .py_2()
                .text_sm()
                .bg(cx.theme().colors().editor_background)
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .block_mouse_except_scroll()
                .child(MarkdownElement::new(description.clone(), markdown_style)),
        )
    }

    fn apply_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Apply",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, not applying"));
                    }
                    Ok(repo.stash_apply(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn pop_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Pop",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, pop aborted"));
                    }
                    Ok(repo.stash_pop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn remove_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Drop",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, drop aborted"));
                    }
                    Ok(repo.stash_drop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await??,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn stash_action<AsyncFn>(
        workspace: &mut Workspace,
        str_action: &str,
        window: &mut Window,
        cx: &mut App,
        callback: AsyncFn,
    ) where
        AsyncFn: AsyncFnOnce(
                Entity<Repository>,
                &SharedString,
                usize,
                Entity<CommitView>,
                WeakEntity<Workspace>,
                &mut AsyncWindowContext,
            ) -> anyhow::Result<()>
            + 'static,
    {
        let Some(commit_view) = workspace.active_item_as::<CommitView>(cx) else {
            return;
        };
        let Some(stash) = commit_view.read(cx).stash else {
            return;
        };
        let sha = commit_view.read(cx).commit.sha.clone();
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("{} stash@{{{}}}?", str_action, stash),
            None,
            &[str_action, "Cancel"],
            cx,
        );

        let workspace_weak = workspace.weak_handle();
        let commit_view_entity = commit_view;

        window
            .spawn(cx, async move |cx| {
                if answer.await != Ok(0) {
                    return anyhow::Ok(());
                }

                let Some(workspace) = workspace_weak.upgrade() else {
                    return Ok(());
                };

                let repo = workspace.update(cx, |workspace, cx| {
                    workspace
                        .panel::<GitPanel>(cx)
                        .and_then(|p| p.read(cx).active_repository.clone())
                });

                let Some(repo) = repo else {
                    return Ok(());
                };

                callback(repo, &sha, stash, commit_view_entity, workspace_weak, cx).await?;
                anyhow::Ok(())
            })
            .detach_and_notify_err(workspace.weak_handle(), window, cx);
    }

    async fn close_commit_view(
        commit_view: Entity<CommitView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> anyhow::Result<()> {
        workspace
            .update_in(cx, |workspace, window, cx| {
                let active_pane = workspace.active_pane();
                let commit_view_id = commit_view.entity_id();
                active_pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(commit_view_id, SaveIntent::Skip, window, cx)
                })
            })?
            .await?;
        anyhow::Ok(())
    }
}

impl language::File for GitBlob {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::local()
    }

    fn path(&self) -> &Arc<RelPath> {
        self.path.as_ref()
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.display_name.as_ref()
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _cx: &App) -> language::proto::File {
        unimplemented!()
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        !self.is_binary
    }
}

pub(crate) async fn build_buffer(
    mut text: String,
    blob: Arc<dyn File>,
    language_registry: &Arc<language::LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Buffer>> {
    let line_ending = LineEnding::detect(&text);
    LineEnding::normalize(&mut text);
    let text = Rope::from(text);
    let language =
        cx.update(|_, cx| language_registry.language_for_file(&blob, Some(&text), cx))?;
    let language = if let Some(language_id) = language {
        language_registry
            .load_language(language_id)
            .await
            .ok()
            .and_then(|e| e.log_err())
    } else {
        None
    };
    let buffer = cx.new(|cx| {
        let buffer = TextBuffer::new_normalized(
            ReplicaId::LOCAL,
            cx.entity_id().as_non_zero_u64().into(),
            line_ending,
            text,
        );
        let mut buffer = Buffer::build(buffer, Some(blob), Capability::ReadWrite, cx);
        buffer.set_language_registry(language_registry.clone());
        buffer.set_language_async(language, cx);
        buffer
    });
    Ok(buffer)
}

async fn build_buffer_diff(
    mut old_text: Option<String>,
    buffer: &Entity<Buffer>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<BufferDiff>> {
    if let Some(old_text) = &mut old_text {
        LineEnding::normalize(old_text);
    }

    let language = cx.update(|_, cx| buffer.read(cx).language().cloned())?;
    let buffer = cx.update(|_, cx| buffer.read(cx).snapshot())?;

    let diff =
        cx.new(|cx| BufferDiff::new(&buffer.text, language, Some(language_registry.clone()), cx));

    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            old_text.map(|old_text| Arc::from(old_text.as_str())),
            buffer.text.clone(),
            cx,
        )
    })
    .await;

    Ok(diff)
}

impl EventEmitter<EditorEvent> for CommitView {}

impl Focusable for CommitView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for CommitView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitCommit).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        let short_sha = self.commit.sha.get(0..7).unwrap_or(&*self.commit.sha);
        if let Some(base) = self.base {
            let base = base.to_string();
            let short_base = base.get(..7).unwrap_or(&base);
            return format!("{short_base}..{short_sha}").into();
        }
        let subject = truncate_and_trailoff(self.commit.message.split('\n').next().unwrap(), 20);
        format!("{short_sha} — {subject}").into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        let short_sha = self.commit.sha.get(0..16).unwrap_or(&*self.commit.sha);
        let subject = self.commit.message.split('\n').next().unwrap();

        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let subject = subject.to_string();
            let short_sha = short_sha.to_string();

            move |_, _| {
                v_flex()
                    .child(Label::new(subject.clone()))
                    .child(
                        Label::new(short_sha.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Commit View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<SplittableEditor>() {
            Some(self.editor.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.read(cx).rhs_editor().clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            });
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let file_statuses = self
            .editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .addon::<CommitDiffAddon>()
            .map(|addon| addon.file_statuses.clone())
            .unwrap_or_default();
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let project = self.project.clone();
        let diff_view_style = self.editor.read(cx).diff_view_style();
        let multibuffer = self.multibuffer.clone();
        Task::ready(Some(cx.new(|cx| {
            let commit_view = cx.weak_entity();
            let editor = cx.new({
                let file_statuses = file_statuses.clone();
                let project = project.clone();
                let workspace_entity = workspace_entity.clone();
                let multibuffer = multibuffer.clone();
                move |cx| {
                    let mut editor = SplittableEditor::new(
                        diff_view_style,
                        multibuffer.clone(),
                        project.clone(),
                        workspace_entity.clone(),
                        window,
                        cx,
                    );
                    editor.hide_default_diff_controls();
                    editor.enable_excerpt_gap_double_click(cx);
                    editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
                    editor.rhs_editor().update(cx, |editor, cx| {
                        editor.set_show_bookmarks(false, cx);
                        editor.set_show_breakpoints(false, cx);
                        editor.set_show_diff_review_button(true, cx);
                        editor.register_addon(CommitDiffAddon {
                            file_statuses,
                            commit_view,
                        });
                    });
                    editor
                }
            });
            let description =
                Self::new_description(&self.commit, project.read(cx).languages().clone(), cx);
            Self {
                editor,
                description,
                message_expanded: self.message_expanded,
                multibuffer: self.multibuffer.clone(),
                commit: self.commit.clone(),
                base: self.base,
                stash: self.stash,
                repository: self.repository.clone(),
                project: self.project.clone(),
                workspace: self.workspace.clone(),
                remote: self.remote.clone(),
                is_shallow_boundary: self.is_shallow_boundary,
                file_filter: self.file_filter.clone(),
                reveal_file: self.reveal_file.clone(),
                files: self.files.clone(),
                _load_diff_task: Task::ready(Ok(())),
            }
        })))
    }
}

impl Render for CommitView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_stash = self.stash.is_some();
        let editor_is_empty = self.editor.read(cx).rhs_editor().read(cx).is_empty(cx);
        let description = self.render_commit_description(window, cx);

        v_flex()
            .key_context(if is_stash { "StashDiff" } else { "CommitDiff" })
            .when(editor_is_empty, |this| {
                // The editor is offscreen until its first excerpt loads, but the tab can already own focus.
                this.track_focus(&self.focus_handle(cx))
            })
            .on_action(cx.listener(Self::open_file_at_head_action))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .map(|this| {
                if editor_is_empty {
                    this.when_some(description, |this, description| {
                        this.child(
                            div()
                                .id("commit-description-scroll")
                                .max_h_full()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(description),
                        )
                    })
                } else {
                    this.child(div().flex_grow(1.).min_h_0().child(
                        SplittableEditor::with_scrollable_header(
                            self.editor.clone(),
                            div().children(description),
                        ),
                    ))
                }
            })
            .when(self.is_shallow_boundary, |this| {
                this.child(self.render_shallow_boundary_notice(cx))
            })
    }
}

pub struct CommitViewToolbar {
    commit_view: Option<WeakEntity<CommitView>>,
    observations: Vec<Subscription>,
    presentation: Option<FilePresentationState>,
    adjacent_files: (Option<BufferId>, Option<BufferId>),
}

impl CommitViewToolbar {
    pub fn new() -> Self {
        Self {
            commit_view: None,
            observations: Vec::new(),
            presentation: None,
            adjacent_files: (None, None),
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for CommitViewToolbar {}

impl Render for CommitViewToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(commit_view) = self.commit_view.as_ref().and_then(|w| w.upgrade()) else {
            return div().into_any_element();
        };

        let (files, editor) = {
            let view = commit_view.read(cx);
            (view.files.clone(), view.editor.clone())
        };
        self.adjacent_files = CommitView::adjacent_files(&files, &editor, cx);
        let (previous, next) = self.adjacent_files;
        let commit_view_ref = commit_view.read(cx);
        let presentation = *self
            .presentation
            .get_or_insert_with(|| commit_view_ref.file_presentation_state(cx));
        let is_stash = commit_view_ref.stash.is_some();

        let (additions, deletions) = commit_view_ref.calculate_changed_lines(cx);

        let commit_sha = commit_view_ref.commit.sha.clone();

        let remote_info = commit_view_ref.remote.as_ref().map(|remote| {
            let provider = remote.host.name();
            let parsed_remote = ParsedGitRemote {
                owner: remote.owner.as_ref().into(),
                repo: remote.repo.as_ref().into(),
            };
            let params = BuildCommitPermalinkParams { sha: &commit_sha };
            let url = remote
                .host
                .build_commit_permalink(&parsed_remote, params)
                .to_string();
            (provider, url)
        });

        let sha_for_graph = commit_sha.to_string();

        let controls = h_flex()
            .debug_selector(|| "commit-diff-controls".into())
            .flex_none()
            .gap_1()
            .children(
                [
                    (
                        "commit-previous-file",
                        IconName::ArrowUp,
                        "Previous File",
                        previous,
                    ),
                    ("commit-next-file", IconName::ArrowDown, "Next File", next),
                ]
                .map(|(id, icon, tooltip, target)| {
                    let commit_view = commit_view.downgrade();
                    IconButton::new(id, icon)
                        .icon_size(IconSize::Small)
                        .aria_label(tooltip)
                        .disabled(target.is_none())
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(move |_, window, cx| {
                            if let Some(target) = target {
                                commit_view
                                    .update(cx, |view, cx| {
                                        view.navigate_to_file(target, window, cx)
                                    })
                                    .log_err();
                            }
                        })
                }),
            )
            .child(Divider::vertical())
            .children(
                [
                    (
                        "commit-collapse-files",
                        IconName::FoldVertical,
                        "Collapse All Files",
                        FilePresentation::Collapsed,
                        presentation.can_collapse,
                    ),
                    (
                        "commit-show-changes",
                        IconName::Diff,
                        "Show Changes Only",
                        FilePresentation::Changes,
                        presentation.can_open_files,
                    ),
                    (
                        "commit-show-full-files",
                        IconName::FileTextOutlined,
                        "Show Full Files",
                        FilePresentation::Full,
                        presentation.can_open_files,
                    ),
                ]
                .map(|(id, icon, tooltip, mode, enabled)| {
                    let commit_view = commit_view.downgrade();
                    IconButton::new(id, icon)
                        .icon_size(IconSize::Small)
                        .aria_label(tooltip)
                        .disabled(!enabled)
                        .toggle_state(presentation.selected == Some(mode))
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(move |_, window, cx| {
                            commit_view
                                .update(cx, |view, cx| {
                                    view.set_file_presentation(None, mode, window, cx)
                                })
                                .log_err();
                        })
                }),
            )
            .child(Divider::vertical())
            .child(DiffStyleControls::new(editor))
            .when(additions > 0 || deletions > 0, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(Divider::vertical())
                        .child(DiffStat::new(
                            "toolbar-diff-stat",
                            additions as usize,
                            deletions as usize,
                        ))
                        .child(Divider::vertical()),
                )
            })
            .child(
                IconButton::new("buffer-search", IconName::MagnifyingGlass)
                    .icon_size(IconSize::Small)
                    .tooltip(move |_, cx| {
                        Tooltip::for_action(
                            "Buffer Search",
                            &zed_actions::buffer_search::Deploy::find(),
                            cx,
                        )
                    })
                    .on_click(|_, window, cx| {
                        window.dispatch_action(
                            Box::new(zed_actions::buffer_search::Deploy::find()),
                            cx,
                        );
                    }),
            )
            .when(!is_stash, |this| {
                this.child(
                    IconButton::new("show-in-git-graph", IconName::GitGraph)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Show in Git Graph"))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::git_graph::OpenAtCommit {
                                    sha: sha_for_graph.clone(),
                                }),
                                cx,
                            );
                        }),
                )
                .children(remote_info.map(|(provider_name, url)| {
                    let icon = ui::git_hosting_provider_icon(provider_name.as_str());

                    IconButton::new("view_on_provider", icon)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(format!("View on {}", provider_name)))
                        .on_click(move |_, _, cx| cx.open_url(&url))
                }))
            });

        let summary = commit_view.update(cx, |view, cx| {
            view.render_commit_summary(&commit_view, window, cx)
        });
        h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(summary)
            .child(controls)
            .into_any_element()
    }
}

impl ToolbarItemView for CommitViewToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.observations.clear();
        self.presentation = None;
        self.adjacent_files = (None, None);
        if let Some(entity) = active_pane_item.and_then(|i| i.act_as::<CommitView>(cx)) {
            let view = entity.read(cx);
            let editor = view.editor.clone();
            let files = view.files.clone();
            let multibuffer = view.multibuffer.clone();
            self.observations = vec![
                cx.observe(&entity, |_, _, cx| cx.notify()),
                cx.observe(&editor, |_, _, cx| cx.notify()),
                cx.observe_global::<settings::SettingsStore>(|this, cx| {
                    this.presentation = None;
                    cx.notify();
                }),
                cx.observe(&files, |this, _, cx| {
                    this.presentation = None;
                    cx.notify();
                }),
                cx.observe(&multibuffer, |this, _, cx| {
                    this.presentation = None;
                    cx.notify();
                }),
                cx.subscribe(
                    &editor,
                    move |this, editor, event: &EditorEvent, cx| match event {
                        EditorEvent::ScrollPositionChanged { .. } => {
                            let adjacent = CommitView::adjacent_files(&files, &editor, cx);
                            if adjacent != this.adjacent_files {
                                this.adjacent_files = adjacent;
                                cx.notify();
                            }
                        }
                        EditorEvent::BufferFoldToggled { .. } => {
                            this.presentation = None;
                            cx.notify();
                        }
                        _ => {}
                    },
                ),
            ];
            self.commit_view = Some(entity.downgrade());
            return ToolbarItemLocation::PrimaryLeft;
        }
        self.commit_view = None;
        ToolbarItemLocation::Hidden
    }

    fn pane_focus_update(
        &mut self,
        _pane_focused: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

fn stash_matches_index(sha: &str, stash_index: usize, repo: &Repository) -> bool {
    repo.stash_entries
        .entries
        .get(stash_index)
        .map(|entry| entry.oid.to_string() == sha)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        EmptyView, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, TouchPhase,
        UpdateGlobal, VisualTestContext, point, size,
    };
    use indoc::indoc;
    use language::{Language, LanguageConfig, LanguageMatcher, markdown_lang};
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    /// Opens a commit view for a commit that modifies `a.txt` and `b.txt`.
    async fn open_test_commit_view(
        file_filter: Option<RepoPath>,
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        open_test_commit_view_with_diff(
            file_filter,
            |path| {
                (
                    Some(format!("{path} old\n").repeat(64)),
                    Some(format!("{path} new\n").repeat(64)),
                )
            },
            cx,
        )
        .await
    }

    async fn open_test_commit_view_with_diff(
        file_filter: Option<RepoPath>,
        file_contents: impl Fn(&str) -> (Option<String>, Option<String>),
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "a.txt": "a new\n", "b.txt": "b new\n" }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Subject\n\nA longer description.".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: ["a.txt", "b.txt"]
                .map(|path| {
                    let (old_text, new_text) = file_contents(path);
                    CommitFile {
                        path: RepoPath::new(path).expect("valid repository path"),
                        old_text,
                        new_text,
                        is_binary: false,
                    }
                })
                .into(),
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let toolbar = workspace.active_pane().read(cx).toolbar().clone();
            let commit_toolbar = cx.new(|_| CommitViewToolbar::new());
            toolbar.update(cx, |toolbar, cx| {
                toolbar.add_item(commit_toolbar, window, cx)
            });
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions {
                        file_filter,
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();
        (commit_view, cx)
    }

    fn folded_files(commit_view: &CommitView, cx: &App) -> usize {
        let editor = commit_view.editor.read(cx).rhs_editor().read(cx);
        commit_view
            .multibuffer
            .read(cx)
            .all_buffers()
            .iter()
            .filter(|buffer| editor.is_buffer_folded(buffer.read(cx).remote_id(), cx))
            .count()
    }

    #[gpui::test]
    async fn test_commit_view_opens_with_defaults(cx: &mut TestAppContext) {
        init_test(cx);
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(!commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 0);
        });
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    async fn test_commit_file_controls_keep_the_current_file(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
        });
        let (view, cx) = open_test_commit_view_with_diff(
            None,
            |path| {
                let context = "unchanged\n".repeat(40);
                (
                    Some(format!(
                        "{context}{}{context}",
                        format!("{path} old\n").repeat(64)
                    )),
                    Some(format!(
                        "{context}{}{context}",
                        format!("{path} new\n").repeat(64)
                    )),
                )
            },
            cx,
        )
        .await;
        cx.simulate_resize(size(px(1200.), px(600.)));
        let (editor, files) =
            view.read_with(cx, |view, _| (view.editor.clone(), view.files.clone()));
        let (first, second) = files.read_with(cx, |files, _| {
            (
                files
                    .entries
                    .first_key_value()
                    .expect("first file")
                    .1
                    .clone(),
                files
                    .entries
                    .last_key_value()
                    .expect("second file")
                    .1
                    .clone(),
            )
        });
        let rhs = editor.read_with(cx, |editor, _| editor.rhs_editor().clone());
        let current_file = |cx: &mut VisualTestContext| {
            rhs.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                CommitView::file_at_scroll_row(&snapshot, editor.scroll_position(cx).y)
            })
        };
        let selected = |cx: &VisualTestContext| {
            view.read_with(cx, |view, cx| view.file_presentation_state(cx).selected)
        };
        let click = |selector, cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let position = cx
                .debug_bounds(selector)
                .expect("commit diff button should be visible")
                .center();
            cx.simulate_click(position, Default::default());
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };

        assert_eq!(selected(cx), Some(FilePresentation::Changes));
        click("ICON-ArrowDown", cx);
        assert_eq!(current_file(cx), Some(second.buffer_id));
        assert_eq!(
            cx.update(|_, cx| CommitView::adjacent_files(&files, &editor, cx)),
            (Some(first.buffer_id), None)
        );
        click("ICON-ArrowUp", cx);
        assert_eq!(current_file(cx), Some(first.buffer_id));

        click("ICON-FoldVertical", cx);
        assert_eq!(selected(cx), Some(FilePresentation::Collapsed));
        assert_eq!(current_file(cx), Some(first.buffer_id));
        click("ICON-ArrowDown", cx);
        assert_eq!(current_file(cx), Some(second.buffer_id));
        click("ICON-ArrowUp", cx);
        click("ICON-Diff", cx);
        assert_eq!(selected(cx), Some(FilePresentation::Changes));
        assert_eq!(current_file(cx), Some(first.buffer_id));

        editor.update(cx, |editor, cx| {
            let multibuffer = editor.rhs_editor().read(cx).buffer().read(cx);
            let snapshot = multibuffer.snapshot(cx);
            let path = snapshot
                .path_for_buffer(first.buffer_id)
                .expect("first file path")
                .clone();
            let buffer = multibuffer
                .buffer(first.buffer_id)
                .expect("first file buffer");
            let diff = multibuffer
                .diff_for(first.buffer_id)
                .expect("first file diff");
            editor.set_excerpts_for_path(
                path,
                buffer,
                first.hunk_ranges.iter().cloned(),
                multibuffer_context_lines(cx) + 2,
                diff,
                cx,
            );
        });
        assert_eq!(selected(cx), None);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let before_hover = cx
            .debug_bounds("commit-file-presentation-a.txt")
            .expect("first file action");
        cx.simulate_mouse_move(before_hover.center(), None, Default::default());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            cx.debug_bounds("commit-file-presentation-a.txt"),
            Some(before_hover)
        );
        click("commit-file-presentation-a.txt", cx);
        assert_eq!(selected(cx), None);
        view.read_with(cx, |view, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            assert!(first.shows_full_file(&snapshot));
            assert!(!second.shows_full_file(&snapshot));
            assert_eq!(folded_files(view, cx), 0);
        });
        click("commit-file-presentation-a.txt", cx);
        assert_eq!(selected(cx), Some(FilePresentation::Changes));
        click("ICON-FileTextOutlined", cx);
        assert_eq!(selected(cx), Some(FilePresentation::Full));

        let hunk_start = first.hunk_ranges.first().expect("first hunk").start;
        rhs.update_in(cx, |editor, window, cx| {
            let snapshot = editor.display_snapshot(cx);
            let multibuffer = snapshot.buffer_snapshot();
            let buffer = multibuffer
                .buffer_for_id(first.buffer_id)
                .expect("first buffer");
            let context_point = language::Point::new(hunk_start.row / 2, 0);
            let anchor = multibuffer
                .anchor_in_excerpt(buffer.anchor_before(context_point))
                .expect("full file context");
            editor.set_scroll_anchor(
                ScrollAnchor {
                    anchor,
                    offset: point(0., 0.),
                },
                window,
                cx,
            );
        });
        click("ICON-Diff", cx);
        assert_eq!(selected(cx), Some(FilePresentation::Changes));
        assert_eq!(current_file(cx), Some(first.buffer_id));
        rhs.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let multibuffer = snapshot.buffer_snapshot();
            let buffer = multibuffer
                .buffer_for_id(first.buffer_id)
                .expect("first buffer");
            let expected = multibuffer
                .anchor_in_buffer(buffer.anchor_before(hunk_start))
                .expect("retained hunk");
            assert_eq!(
                editor.scroll_position(cx).y,
                expected.to_display_point(&snapshot).row().as_f64()
                    - f64::from(snapshot.buffer_header_height())
            );
        });
    }

    #[gpui::test]
    async fn test_commit_file_controls_reopen_whole_file_additions_and_deletions(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (view, cx) = open_test_commit_view_with_diff(
            None,
            |path| {
                let contents = Some("file contents\n".repeat(32));
                if path == "a.txt" {
                    (None, contents)
                } else {
                    (contents, None)
                }
            },
            cx,
        )
        .await;
        cx.simulate_resize(size(px(1200.), px(600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("commit-file-presentation-a.txt").is_none());
        assert!(cx.debug_bounds("commit-file-presentation-b.txt").is_none());
        for presentation in [FilePresentation::Full, FilePresentation::Changes] {
            view.update_in(cx, |view, window, cx| {
                view.set_file_presentation(None, FilePresentation::Collapsed, window, cx);
                assert_eq!(folded_files(view, cx), 2);
                assert!(view.file_presentation_state(cx).can_open_files);
                view.set_file_presentation(None, presentation, window, cx);
                assert_eq!(folded_files(view, cx), 0);
                assert_eq!(
                    view.file_presentation_state(cx).selected,
                    Some(FilePresentation::Changes)
                );
            });
        }
    }

    #[gpui::test]
    async fn test_commit_view_keeps_summary_visible_with_sticky_file_headers(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
        });

        let (commit_view, cx) = open_test_commit_view(None, cx).await;
        cx.simulate_resize(size(px(1200.), px(600.)));
        let splittable = commit_view.read_with(cx, |view, _| view.editor.clone());
        let rhs = splittable.read_with(cx, |editor, _| editor.rhs_editor().clone());

        cx.update(|window, cx| {
            let search_bar = cx.new(|cx| search::BufferSearchBar::new(None, window, cx));
            let location = search_bar.update(cx, |bar, cx| {
                bar.set_active_pane_item(Some(&commit_view), window, cx)
            });
            assert_eq!(location, ToolbarItemLocation::Hidden);
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let copy_button = cx.debug_bounds("commit-copy-sha").expect("copy SHA button");
        let controls = cx
            .debug_bounds("commit-diff-controls")
            .expect("diff controls");
        let unified = cx.debug_bounds("ICON-DiffUnified").expect("unified toggle");
        assert!(controls.contains(&unified.center()));
        assert!(copy_button.right() < controls.left());
        cx.simulate_click(copy_button.center(), Default::default());
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(commit_view.read(cx).commit.sha.as_ref()),
            );
        });
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));

        for split in [false, true] {
            if split {
                splittable.update_in(cx, |editor, window, cx| editor.split(window, cx));
            }
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert_eq!(
                splittable.read_with(cx, |editor, _| editor.is_split()),
                split
            );

            let metadata_rows =
                splittable.read_with(cx, |editor, _| editor.scrollable_header_rows());
            assert_eq!(metadata_rows, 0);
            assert!(cx.debug_bounds("open-file-button").is_some());
            let (file_headers, pointer) = rhs.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let file_headers: Vec<_> = snapshot
                    .blocks_in_range(DisplayRow(0)..snapshot.max_point().row())
                    .filter_map(|(row, block)| match block {
                        Block::BufferHeader { excerpt, .. } => Some((row, excerpt.buffer_id())),
                        _ => None,
                    })
                    .collect();
                let pointer = editor
                    .last_bounds()
                    .expect("editor should be laid out")
                    .origin
                    + point(px(40.), px(4.));
                (file_headers, pointer)
            });
            let [(first_row, first_file), (second_row, second_file)] = file_headers.as_slice()
            else {
                panic!("expected both file headers");
            };
            assert_eq!(first_row.0, metadata_rows);
            if let Some(lhs) = splittable.read_with(cx, |editor, _| editor.lhs_editor().cloned()) {
                lhs.update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    let first_header_row = snapshot
                        .blocks_in_range(DisplayRow(0)..snapshot.max_point().row())
                        .find_map(|(row, block)| block.is_buffer_header().then_some(row));
                    assert_eq!(first_header_row, Some(*first_row));
                });
            }

            let send_scroll = |lines, cx: &mut VisualTestContext| {
                cx.simulate_event(ScrollEvent {
                    position: pointer,
                    delta: ScrollDelta::Lines(point(0., lines)),
                    modifiers: Default::default(),
                    touch_phase: TouchPhase::Moved,
                    source: ScrollSource::Pointer,
                });
                cx.update(|window, cx| window.draw(cx).clear(cx));
            };

            let summary = cx.debug_bounds("commit-summary").expect("commit summary");
            for (row, file) in [(first_row, first_file), (second_row, second_file)] {
                rhs.update_in(cx, |editor, window, cx| {
                    editor.set_scroll_position(point(0., row.as_f64() + 1.), window, cx);
                });
                rhs.update(cx, |editor, cx| {
                    let position = editor.scroll_position(cx).y;
                    assert_eq!(
                        editor
                            .display_snapshot(cx)
                            .sticky_header_excerpt(position)
                            .map(|header| header.excerpt.buffer_id()),
                        Some(*file),
                    );
                });
                cx.update(|window, cx| window.draw(cx).clear(cx));
                assert_eq!(cx.debug_bounds("commit-summary"), Some(summary));
            }

            cx.update(|window, cx| window.draw(cx).clear(cx));
            send_scroll(second_row.0 as f32 + 20., cx);
            assert_eq!(
                rhs.update(cx, |editor, cx| editor.scroll_position(cx).y),
                0.
            );
        }

        let disclosure = cx
            .debug_bounds("commit-description-disclosure")
            .expect("commit description disclosure");
        rhs.update_in(cx, |editor, window, cx| {
            editor.set_scroll_position(point(0., 10.), window, cx);
        });
        cx.simulate_click(disclosure.center(), Default::default());
        assert!(commit_view.read_with(cx, |view, _| view.message_expanded));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(splittable.read_with(cx, |editor, _| editor.scrollable_header_rows()) > 0);
        assert_eq!(
            rhs.update(cx, |editor, cx| editor.scroll_position(cx).y),
            0.
        );
        assert!(cx.debug_bounds("commit-description").is_some());
        cx.simulate_click(disclosure.center(), Default::default());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            splittable.read_with(cx, |editor, _| editor.scrollable_header_rows()),
            0
        );
    }

    #[gpui::test]
    async fn test_commit_view_settings_expand_description_and_collapse_files(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let commit_view = settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default();
                    commit_view.expand_description = Some(true);
                    commit_view.expand_files = Some(false);
                })
            });
        });
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 2);
        });
    }

    #[gpui::test]
    async fn test_commit_view_filtered_to_file_ignores_collapse_files(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default()
                        .expand_files = Some(false);
                })
            });
        });
        let file_filter = RepoPath::new("a.txt").expect("valid repository path");
        let (commit_view, cx) = open_test_commit_view(Some(file_filter), cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert_eq!(folded_files(commit_view, cx), 0);
        });
    }

    #[gpui::test]
    async fn test_build_buffer_resolves_injected_languages(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.add(markdown_lang());
        language_registry.add(Arc::new(markdown_inline_lang()));

        let window = cx.add_window(|_, _| EmptyView);
        let mut async_cx = window
            .update(cx, |_, window, cx| window.to_async(cx))
            .expect("window should be open");

        let text = indoc! {"
            # Title

            Some *emphasized* text.
        "}
        .to_string();
        let blob = Arc::new(GitBlob {
            path: RepoPath::new("notes.md").unwrap(),
            worktree_id: WorktreeId::from_usize(0),
            is_deleted: false,
            is_binary: false,
            display_name: "abc1234 - notes.md".into(),
        }) as Arc<dyn File>;

        let buffer = build_buffer(text, blob, &language_registry, &mut async_cx)
            .await
            .expect("buffer should build");

        cx.run_until_parked();

        buffer.read_with(cx, |buffer, _| {
            let language = buffer.language().expect("buffer should have a language");
            assert_eq!(language.name().as_ref(), "Markdown");

            let layers = buffer
                .snapshot()
                .syntax_layers()
                .map(|layer| layer.language.name().to_string())
                .collect::<Vec<_>>();
            assert!(
                layers.iter().any(|name| name == "Markdown-Inline"),
                "emphasis, links, and fenced code blocks are highlighted by the injected \
                 Markdown-Inline grammar, but the buffer parsed with layers {layers:?}",
            );
        });
    }

    #[gpui::test]
    fn test_git_blob_language_detection_ignores_display_name(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(r#"{"file_types":{"JSONC":["tsconfig*.json"]}}"#, cx)
                .expect("valid file type settings");
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.register_test_language(LanguageConfig {
            name: "JSON".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["json".into(), "flake.lock".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        language_registry.register_test_language(LanguageConfig {
            name: "JSONC".into(),
            ..LanguageConfig::default()
        });

        let languages = cx.update(|cx| {
            [
                ("flake.lock", "abc1234 - flake.lock"),
                ("flake.lock", "flake.lock @ abc1234"),
                ("nix/flake.lock", "abc1234 - flake.lock"),
                ("nix/flake.lock", "flake.lock @ abc1234"),
                ("web/tsconfig.json", "abc1234 - tsconfig.json"),
                ("web/tsconfig.json", "tsconfig.json @ abc1234"),
            ]
            .map(|(path, display_name)| {
                let blob = Arc::new(GitBlob {
                    path: RepoPath::new(path).expect("valid repository path"),
                    worktree_id: WorktreeId::from_usize(0),
                    is_deleted: false,
                    is_binary: false,
                    display_name: display_name.to_string(),
                }) as Arc<dyn File>;
                assert_eq!(blob.file_system_abs_path(cx), None);
                language_registry
                    .language_for_file(&blob, None, cx)
                    .and_then(|id| language_registry.language_name_for_id(id))
                    .map(|name| name.to_string())
            })
        });

        assert_eq!(
            languages.each_ref().map(|name| name.as_deref()),
            [
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSONC"),
                Some("JSONC"),
            ]
        );
    }

    #[gpui::test]
    async fn test_reveal_file_preserves_header_position(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);

            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.txt": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            commit_timestamp: 0,
            author_email: "dino@zed.dev".into(),
            author_name: "dino".into(),
        };

        let make_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let commit_diff = CommitDiff {
            files: vec![make_file("a.txt"), make_file("b.txt"), make_file("c.txt")],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.txt").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.txt").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            // Assert that the `Block::BufferHeader` for b.txt is at the viewport top.
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // Confirm that, even though the revealed file's hunks were
                    // added first to the multibuffer, the final order is
                    // unaffected by this.
                    assert_eq!(
                        display_snapshot
                            .blocks_in_range(DisplayRow(0)..max_display_row)
                            .filter_map(|(_display_row, block)| match block {
                                Block::BufferHeader { excerpt, .. } => {
                                    let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                    let file = buffer.file()?;
                                    Some(file.path().as_unix_str().to_owned())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>(),
                        ["a.txt", "b.txt", "c.txt"]
                    );

                    let (display_row, anchor) = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::BufferHeader { excerpt, .. } => {
                                let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path)
                                    .then_some((display_row, excerpt.start_anchor))
                            }
                            _ => None,
                        })
                        .expect("b.txt should have a file header");

                    // Assert that the editor's scroll is anchored to the buffer
                    // header block for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!((scroll_position.y - display_row.as_f64()).abs() < 0.001);

                    // Assert that the editor's cursor is at the first excerpt
                    // of the revealed file.
                    let selections = editor.selections.all::<language::Point>(&display_snapshot);
                    let selection = selections.first().expect("should have one selection");
                    let expected_point = multi_buffer::ToPoint::to_point(
                        &anchor,
                        display_snapshot.buffer_snapshot(),
                    );
                    assert_eq!(selections.len(), 1);
                    assert_eq!(selection.start, expected_point);
                    assert_eq!(selection.end, expected_point);
                });
            });
        });
    }

    #[gpui::test]
    async fn test_reveal_binary_file_preserves_folded_header_position(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.bin": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            ..Default::default()
        };

        let make_text_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let binary_file = CommitFile {
            path: RepoPath::new("b.bin").expect("should be valid repository path"),
            old_text: Some(String::new()),
            new_text: Some(String::new()),
            is_binary: true,
        };

        let commit_diff = CommitDiff {
            files: vec![
                make_text_file("a.txt"),
                binary_file,
                make_text_file("c.txt"),
            ],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.bin").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.bin").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // A folded buffer is displayed as a `Block::FoldedBuffer`
                    // instead of a `Block::BufferHeader`, so finding one for
                    // the revealed file also confirms that it was folded.
                    let display_row = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::FoldedBuffer { first_excerpt, .. } => {
                                let buffer = first_excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path).then_some(display_row)
                            }
                            _ => None,
                        })
                        .expect("b.bin should be folded");

                    // Confirm that a.txt was inserted before the revealed file,
                    // otherwise the scroll position would trivially match.
                    assert!(display_row > DisplayRow(0));

                    // Assert that the editor's scroll is anchored to the folded
                    // buffer header for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!(
                        (scroll_position.y - display_row.as_f64()).abs() < 0.001,
                        "folded header is at row {}, but the scroll position is {}",
                        display_row.as_f64(),
                        scroll_position.y,
                    );
                });
            });
        });
    }

    fn markdown_inline_lang() -> Language {
        Language::new(
            LanguageConfig {
                name: "Markdown-Inline".into(),
                hidden: true,
                ..LanguageConfig::default()
            },
            Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        )
        .with_highlights_query("(emphasis) @emphasis")
        .unwrap()
    }
}
