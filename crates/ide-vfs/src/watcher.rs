use anyhow::{Context, Result};
use notify::event::ModifyKind;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct WorkspaceWatchEvent {
    pub modified: Vec<PathBuf>,
    pub structure_changed: bool,
}

#[derive(Default)]
struct PendingWatchState {
    modified: BTreeSet<PathBuf>,
    structure_changed: bool,
}

pub struct WorkspaceFileWatcher {
    _watcher: RecommendedWatcher,
    pending: Arc<Mutex<PendingWatchState>>,
}

impl WorkspaceFileWatcher {
    pub fn start(root: &Path, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) -> Result<Self> {
        let root_buf = root.to_path_buf();
        let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let pending = Arc::new(Mutex::new(PendingWatchState::default()));
        let pending_cb = Arc::clone(&pending);

        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let Ok(event) = res else {
                    return;
                };
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                let relevant_paths: Vec<PathBuf> = event
                    .paths
                    .into_iter()
                    .filter(|p| !should_ignore_watch_path(p, &root_buf, &canonical_root))
                    .collect();
                if relevant_paths.is_empty() {
                    return;
                }

                let mut recorded_any = false;
                {
                    let mut state = pending_cb.lock();
                    match event.kind {
                        EventKind::Create(_) => {
                            state.structure_changed = true;
                            for path in relevant_paths {
                                if !path.is_dir() {
                                    state.modified.insert(path);
                                }
                            }
                            recorded_any = true;
                        }
                        EventKind::Remove(_) => {
                            state.structure_changed = true;
                            recorded_any = true;
                        }
                        EventKind::Modify(ModifyKind::Name(_)) => {
                            state.structure_changed = true;
                            for path in relevant_paths {
                                if !path.is_dir() {
                                    state.modified.insert(path);
                                }
                            }
                            recorded_any = true;
                        }
                        EventKind::Modify(_) | EventKind::Any | EventKind::Other => {
                            for path in relevant_paths {
                                if !path.is_dir() {
                                    state.modified.insert(path);
                                    recorded_any = true;
                                }
                            }
                        }
                        EventKind::Access(_) => {}
                    }
                }

                if recorded_any {
                    if let Some(ref cb) = wakeup {
                        cb();
                    }
                }
            },
            Config::default(),
        )
        .context("Failed to initialize workspace file watcher")?;

        watcher
            .watch(root, RecursiveMode::Recursive)
            .with_context(|| format!("Failed to watch workspace directory: {}", root.display()))?;

        Ok(Self {
            _watcher: watcher,
            pending,
        })
    }

    pub fn poll_events(&self) -> Option<WorkspaceWatchEvent> {
        let mut state = self.pending.lock();
        if state.modified.is_empty() && !state.structure_changed {
            return None;
        }
        let modified = std::mem::take(&mut state.modified).into_iter().collect();
        let structure_changed = state.structure_changed;
        state.structure_changed = false;
        Some(WorkspaceWatchEvent {
            modified,
            structure_changed,
        })
    }
}

fn should_ignore_watch_path(path: &Path, root: &Path, canonical_root: &Path) -> bool {
    let rel = path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(canonical_root))
        .unwrap_or(path);
    for comp in rel.components() {
        if let Component::Normal(os_name) = comp {
            let name = os_name.to_string_lossy();
            if matches!(
                name.as_ref(),
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | "dist"
                    | "build"
                    | "out"
                    | ".next"
                    | ".nuxt"
                    | ".output"
                    | ".vite"
                    | ".vitepress"
                    | ".pnpm-store"
                    | ".yarn"
                    | ".pnp"
                    | ".parcel-cache"
                    | ".svelte-kit"
                    | ".astro"
                    | ".angular"
                    | ".umi"
                    | ".dumi"
                    | ".webpack"
                    | ".nx"
                    | ".nitro"
                    | ".cache"
                    | ".turbo"
                    | "coverage"
                    | "storybook-static"
                    | ".storybook-static"
                    | "unpackage"
                    | "miniprogram_npm"
                    | "bower_components"
                    | "jspm_packages"
                    | "vendor"
                    | ".idea"
            ) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_watcher_ignores_vue_and_frontend_build_caches() {
        let root = Path::new("D:/proj/vue-app");
        assert!(should_ignore_watch_path(&root.join("node_modules/vue/index.js"), root, root));
        assert!(should_ignore_watch_path(&root.join(".nuxt/types/imports.d.ts"), root, root));
        assert!(should_ignore_watch_path(&root.join(".output/server/index.mjs"), root, root));
        assert!(should_ignore_watch_path(&root.join(".vite/deps/chunk.js"), root, root));
        assert!(should_ignore_watch_path(&root.join("unpackage/dist/app.js"), root, root));
        assert!(should_ignore_watch_path(&root.join("dist/assets/index.js"), root, root));
        assert!(!should_ignore_watch_path(&root.join("src/App.vue"), root, root));
        assert!(!should_ignore_watch_path(&root.join("src/components/UserCard.vue"), root, root));
    }
}
