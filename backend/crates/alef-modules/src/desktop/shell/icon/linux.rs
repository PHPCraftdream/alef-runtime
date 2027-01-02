// SPDX-License-Identifier: MIT OR Apache-2.0
//! Linux icons from GIO content types and installed Freedesktop icon theme assets.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use gdk_pixbuf::Pixbuf;
use gio::prelude::*;

use super::icon::{
    generic_fallback, mime_to_extension, rgba_to_png, IconImage, IconKind, IconTarget, JobReceiver,
};
use super::icon::{run_worker_loop, IconBackend};

const THEME_ROOTS: &[&str] = &[
    "/usr/local/share/icons",
    "/usr/share/icons",
    "/usr/local/share/pixmaps",
    "/usr/share/pixmaps",
];
struct LinuxBackend {
    index: OnceLock<ThemeIndex>,
}

impl LinuxBackend {
    fn new() -> Self {
        Self {
            index: OnceLock::new(),
        }
    }

    fn theme_index(&self) -> &ThemeIndex {
        self.index
            .get_or_init(|| ThemeIndex::build(&ThemeConfig::production()))
    }
}

impl IconBackend for LinuxBackend {
    fn render(
        &mut self,
        target: &IconTarget,
        size: u32,
    ) -> Result<IconImage, alef_core::AlefError> {
        render_with_index(target, size, self.theme_index()).or_else(|error| match target {
            IconTarget::Path(_) => Err(error),
            _ => Ok(generic_fallback()),
        })
    }
}

pub(crate) fn worker_loop(receiver: JobReceiver) {
    run_worker_loop(receiver, LinuxBackend::new());
}

#[derive(Clone, Debug)]
struct ThemeConfig {
    roots: Vec<PathBuf>,
    preferred: Option<String>,
}

impl ThemeConfig {
    fn production() -> Self {
        let home = std::env::var_os("HOME");
        let data_dirs = std::env::var_os("XDG_DATA_DIRS");
        Self {
            roots: icon_roots_with_system(home.as_deref(), data_dirs.as_deref(), THEME_ROOTS),
            preferred: preferred_theme(),
        }
    }
}

fn icon_for_with_config(
    target: &IconTarget,
    size: u32,
    config: &ThemeConfig,
) -> Result<IconImage, alef_core::AlefError> {
    render_with_index(target, size, &ThemeIndex::build(config))
}

fn render_with_index(
    target: &IconTarget,
    size: u32,
    index: &ThemeIndex,
) -> Result<IconImage, alef_core::AlefError> {
    let icon = match target {
        IconTarget::Path(path) => {
            let file = gio::File::for_path(&path.path);
            let info = file
                .query_info(
                    "standard::icon",
                    gio::FileQueryInfoFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .map_err(internal)?;
            info.icon()
                .ok_or_else(|| internal("GIO path has no icon"))?
        }
        IconTarget::Extension(extension) => {
            let filename = format!(
                "alef-icon.{}",
                super::icon::extension_key(&extension.extension)
            );
            let (content_type, _) = gio::content_type_guess(Some(filename), &[]);
            gio::content_type_get_icon(content_type.as_str())
        }
        IconTarget::Mime(mime) => {
            let mime = mime.mime.split(';').next().unwrap_or("").trim();
            let content_type = if let Some(ext) = mime_to_extension(mime) {
                gio::content_type_guess(Some(format!("alef-icon.{ext}")), &[]).0
            } else {
                gio::content_type_from_mime_type(mime)
                    .ok_or_else(|| invalid("shell.fileIcon: unsupported mime type"))?
            };
            gio::content_type_get_icon(content_type.as_str())
        }
        IconTarget::Kind(kind) => {
            let name = match kind.kind {
                IconKind::Folder => "folder",
                IconKind::File => "text-x-generic",
                IconKind::Drive => "drive-harddisk",
            };
            gio::ThemedIcon::with_default_fallbacks(name).upcast()
        }
    };
    let requested = i32::try_from(size).map_err(|_| internal("icon size overflow"))?;
    let path = match resolve_icon(&icon, size, index) {
        Some(path) => path,
        None => return Ok(generic_fallback()),
    };
    let pixbuf = match Pixbuf::from_file_at_scale(path, requested, requested, true) {
        Ok(pixbuf) => pixbuf,
        Err(_) => return Ok(generic_fallback()),
    };
    let width = u32::try_from(pixbuf.width()).map_err(|_| internal("invalid pixbuf width"))?;
    let height = u32::try_from(pixbuf.height()).map_err(|_| internal("invalid pixbuf height"))?;
    let rgba = pixbuf_to_rgba(&pixbuf)?;
    let png = rgba_to_png(width, height, &rgba)?;
    Ok(IconImage { width, height, png })
}

fn resolve_icon(icon: &gio::Icon, requested: u32, index: &ThemeIndex) -> Option<PathBuf> {
    if let Some(file_icon) = icon.downcast_ref::<gio::FileIcon>() {
        let path = file_icon.file().path()?;
        return path.is_file().then_some(path);
    }
    let themed = icon.downcast_ref::<gio::ThemedIcon>()?;
    let names: Vec<String> = themed.names().iter().map(ToString::to_string).collect();
    index.resolve(&names, requested)
}

fn icon_roots_with_system(
    home: Option<&std::ffi::OsStr>,
    data_dirs: Option<&std::ffi::OsStr>,
    system_roots: &[&str],
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home {
        let home = PathBuf::from(home);
        roots.push(home.join(".local/share/icons"));
        roots.push(home.join(".icons"));
    }
    if let Some(data_dirs) = data_dirs {
        roots.extend(std::env::split_paths(data_dirs).map(|dir| dir.join("icons")));
    }
    roots.extend(system_roots.iter().map(PathBuf::from));
    roots
}

const SIZED_DIRS: &[(u32, &str)] = &[
    (16, "16x16"),
    (24, "24x24"),
    (32, "32x32"),
    (48, "48x48"),
    (64, "64x64"),
    (128, "128x128"),
    (256, "256x256"),
];
const CONTEXTS: &[&str] = &[
    "mimetypes",
    "apps",
    "places",
    "devices",
    "status",
    "actions",
];
const SIZED_EXTS: &[&str] = &["png", "svg", "xpm"];
const SCALABLE_EXTS: &[&str] = &["svg", "png", "xpm"];

#[derive(Clone, Debug)]
struct IndexedIcon {
    path: PathBuf,
    root_idx: usize,
    theme_idx: usize,
    size: Option<u32>,
    context_idx: usize,
    ext_idx: usize,
}

#[derive(Clone, Debug, Default)]
struct ThemeIndex {
    entries: HashMap<String, Vec<IndexedIcon>>,
}

impl ThemeIndex {
    fn build(config: &ThemeConfig) -> Self {
        let mut entries = HashMap::new();
        for (root_idx, root) in config.roots.iter().enumerate() {
            if !root.is_dir() {
                continue;
            }
            let themes = theme_order(root, config.preferred.clone());
            for (theme_idx, theme) in themes.iter().enumerate() {
                let theme_dir = root.join(theme);
                if !theme_dir.is_dir() {
                    continue;
                }
                scan_theme(&mut entries, &theme_dir, root_idx, theme_idx);
            }
            scan_dir(
                &mut entries,
                root,
                root_idx,
                usize::MAX,
                None,
                usize::MAX,
                SCALABLE_EXTS,
            );
        }
        Self { entries }
    }

    fn resolve(&self, names: &[String], requested: u32) -> Option<PathBuf> {
        let mut best: Option<(SortKey, &Path)> = None;
        for (name_idx, name) in names.iter().enumerate() {
            let Some(matches) = self.entries.get(name) else {
                continue;
            };
            for entry in matches {
                let key = (
                    entry.root_idx,
                    name_idx,
                    entry.theme_idx,
                    size_rank(entry.size, requested),
                    entry.context_idx,
                    entry.ext_idx,
                );
                if best.is_none_or(|(best_key, _)| key < best_key) {
                    best = Some((key, entry.path.as_path()));
                }
            }
        }
        best.map(|(_, path)| path.to_path_buf())
    }
}

type SortKey = (usize, usize, usize, (u8, u64), usize, usize);

fn size_rank(size: Option<u32>, requested: u32) -> (u8, u64) {
    match size {
        Some(size) if size == requested => (0, 0),
        Some(size) if size > requested => (1, u64::from(size)),
        Some(size) => (2, u64::from(u32::MAX - size)),
        None => (3, 0),
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_dir(
    entries: &mut HashMap<String, Vec<IndexedIcon>>,
    dir: &Path,
    root_idx: usize,
    theme_idx: usize,
    size: Option<u32>,
    context_idx: usize,
    extensions: &[&str],
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((name, extension)) = file_name.rsplit_once('.') else {
            continue;
        };
        let Some(ext_idx) = extensions
            .iter()
            .position(|candidate| *candidate == extension)
        else {
            continue;
        };
        entries
            .entry(name.to_owned())
            .or_default()
            .push(IndexedIcon {
                path,
                root_idx,
                theme_idx,
                size,
                context_idx,
                ext_idx,
            });
    }
}

fn scan_theme(
    entries: &mut HashMap<String, Vec<IndexedIcon>>,
    theme_dir: &Path,
    root_idx: usize,
    theme_idx: usize,
) {
    for (size, dir) in SIZED_DIRS {
        for (context_idx, context) in CONTEXTS.iter().enumerate() {
            scan_dir(
                entries,
                &theme_dir.join(*dir).join(context),
                root_idx,
                theme_idx,
                Some(*size),
                context_idx,
                SIZED_EXTS,
            );
        }
    }
    for (context_idx, context) in CONTEXTS.iter().enumerate() {
        scan_dir(
            entries,
            &theme_dir.join("scalable").join(context),
            root_idx,
            theme_idx,
            None,
            context_idx,
            SCALABLE_EXTS,
        );
    }
}

#[cfg(test)]
fn find_named_icon(
    root: &Path,
    name: &str,
    requested: u32,
    preferred: Option<&str>,
) -> Option<PathBuf> {
    let config = ThemeConfig {
        roots: vec![root.to_path_buf()],
        preferred: preferred.map(str::to_owned),
    };
    ThemeIndex::build(&config).resolve(&[name.to_owned()], requested)
}

fn preferred_theme() -> Option<String> {
    let source = gio::SettingsSchemaSource::default()?;
    let schema = source.lookup("org.gnome.desktop.interface", true)?;
    if !schema.has_key("icon-theme") {
        return None;
    }
    let settings = gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None);
    let theme = settings.string("icon-theme").to_string();
    (!theme.is_empty()).then_some(theme)
}

fn theme_name_is_safe(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn theme_order(root: &Path, preferred: Option<String>) -> Vec<String> {
    const FALLBACKS: [&str; 2] = ["Adwaita", "hicolor"];

    fn visit(root: &Path, name: &str, order: &mut Vec<String>) {
        const MAX_THEMES: usize = 32;
        const FALLBACKS: [&str; 2] = ["Adwaita", "hicolor"];
        if !theme_name_is_safe(name) || order.iter().any(|item| item == name) {
            return;
        }
        let missing_fallbacks = FALLBACKS
            .iter()
            .filter(|fallback| !order.iter().any(|item| item == **fallback))
            .count();
        let reserve_after = missing_fallbacks - usize::from(FALLBACKS.contains(&name));
        if order.len() + 1 + reserve_after > MAX_THEMES {
            return;
        }
        order.push(name.to_owned());

        let Ok(text) = fs::read_to_string(root.join(name).join("index.theme")) else {
            return;
        };
        let mut in_icon_theme = false;
        let mut parents = Vec::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                in_icon_theme = line == "[Icon Theme]";
            } else if in_icon_theme {
                if let Some(value) = line.strip_prefix("Inherits=") {
                    parents.extend(
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|parent| theme_name_is_safe(parent))
                            .map(str::to_owned),
                    );
                }
            }
        }
        for parent in parents {
            visit(root, &parent, order);
        }
    }

    let mut order = Vec::new();
    if let Some(theme) = preferred {
        visit(root, &theme, &mut order);
    }
    for fallback in FALLBACKS {
        visit(root, fallback, &mut order);
    }
    order
}

#[cfg(test)]
fn find_theme_icon(theme: &Path, name: &str, requested: u32) -> Option<PathBuf> {
    let mut entries = HashMap::new();
    scan_theme(&mut entries, theme, 0, 0);
    ThemeIndex { entries }.resolve(&[name.to_owned()], requested)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixbuf_rgb_accepts_omitted_final_row_padding() {
        assert_eq!(
            pixbuf_bytes_to_rgba(&[10, 20, 30], 1, 1, 3, 4).unwrap(),
            [10, 20, 30, 255]
        );
        assert_eq!(
            pixbuf_bytes_to_rgba(&[1, 2, 3, 99, 5, 6, 7], 1, 2, 3, 4).unwrap(),
            [1, 2, 3, 255, 5, 6, 7, 255]
        );
    }

    #[test]
    fn pixbuf_conversion_rejects_short_data_and_empty_dimensions() {
        assert!(pixbuf_bytes_to_rgba(&[1, 2], 1, 1, 3, 4).is_err());
        assert!(pixbuf_bytes_to_rgba(&[], 0, 1, 3, 0).is_err());
    }

    #[test]
    fn theme_search_reaches_standard_sized_mimetype_paths_and_inheritance() {
        let root = tempfile::tempdir().expect("tempdir");
        let theme = root.path().join("Custom");
        fs::create_dir_all(theme.join("32x32/mimetypes")).expect("theme directory");
        fs::write(
            theme.join("index.theme"),
            "[Icon Theme]\nInherits=Parent\n[32x32/status]\nSize=32\n",
        )
        .expect("index");
        let inherited = root.path().join("Parent/32x32/mimetypes");
        fs::create_dir_all(&inherited).expect("inherited directory");
        fs::write(inherited.join("application-x-test.png"), b"test").expect("inherited icon");
        assert_eq!(
            find_named_icon(root.path(), "application-x-test", 24, Some("Custom")),
            Some(
                root.path()
                    .join("Parent/32x32/mimetypes/application-x-test.png")
            )
        );
    }

    #[test]
    fn unsafe_preferred_theme_name_is_ignored() {
        let root = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            theme_order(root.path(), Some("../outside".to_owned())),
            ["Adwaita", "hicolor"]
        );
        let root = tempfile::tempdir().expect("tempdir");
        let inherited = root.path().join("A/index.theme");
        fs::create_dir_all(root.path().join("A")).expect("theme");
        fs::write(&inherited, "[Icon Theme]\nInherits=hicolor,Other\n").expect("index");
        let branch = root.path().join("Other/index.theme");
        fs::create_dir_all(root.path().join("Other")).expect("other theme");
        fs::write(&branch, "[Icon Theme]\nInherits=Nested\n").expect("other index");
        assert_eq!(
            theme_order(root.path(), Some("A".to_owned())),
            ["A", "hicolor", "Other", "Nested", "Adwaita"]
        );
    }

    #[test]
    fn theme_inheritance_cycles_terminate_and_theme_count_is_bounded() {
        let root = tempfile::tempdir().expect("tempdir");
        for (theme, parent) in [("A", "B"), ("B", "A,../outside")] {
            let directory = root.path().join(theme);
            fs::create_dir_all(&directory).expect("theme directory");
            fs::write(
                directory.join("index.theme"),
                format!("[Icon Theme]\nInherits={parent}\n"),
            )
            .expect("index");
        }
        assert_eq!(
            theme_order(root.path(), Some("A".to_owned())),
            ["A", "B", "Adwaita", "hicolor"]
        );

        let root = tempfile::tempdir().expect("nested theme root");
        for (name, inherits) in [("A", "B,C"), ("B", "D")] {
            fs::create_dir_all(root.path().join(name)).expect("theme directory");
            fs::write(
                root.path().join(name).join("index.theme"),
                format!("[Icon Theme]\nInherits={inherits}\n"),
            )
            .expect("index");
        }
        assert_eq!(
            theme_order(root.path(), Some("A".to_owned())),
            ["A", "B", "D", "C", "Adwaita", "hicolor"]
        );

        let parents = (0..40)
            .map(|index| format!("Theme{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let root = tempfile::tempdir().expect("bounded theme root");
        fs::create_dir_all(root.path().join("A")).expect("theme A");
        fs::write(
            root.path().join("A/index.theme"),
            format!("[Icon Theme]\nInherits={parents}\n"),
        )
        .expect("index");
        assert_eq!(theme_order(root.path(), Some("A".to_owned())).len(), 32);
        fs::write(
            root.path().join("A/index.theme"),
            format!(
                "[Icon Theme]\nInherits={}\n",
                (0..30)
                    .map(|index| format!("T{index}"))
                    .chain(["hicolor".to_owned(), "Later".to_owned()])
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        )
        .expect("capacity index");
        let capacity = theme_order(root.path(), Some("A".to_owned()));
        assert_eq!(capacity.len(), 32);
        assert_eq!(capacity[31], "Adwaita");
        assert!(capacity.contains(&"hicolor".to_owned()));

        let exact = (0..29).map(|index| format!("T{index}")).collect::<Vec<_>>();
        fs::write(
            root.path().join("A/index.theme"),
            format!("[Icon Theme]\nInherits={}\n", exact.join(",")),
        )
        .expect("index");
        let order = theme_order(root.path(), Some("A".to_owned()));
        assert_eq!(order.len(), 32);
        assert!(order.contains(&"Adwaita".to_owned()));
        assert!(order.contains(&"hicolor".to_owned()));
    }

    #[test]
    fn configured_hicolor_precedes_adwaita_assets() {
        let root = tempfile::tempdir().expect("theme root");
        fs::create_dir_all(root.path().join("hicolor/32x32/mimetypes")).expect("hicolor");
        fs::create_dir_all(root.path().join("Adwaita/32x32/mimetypes")).expect("Adwaita");
        fs::write(root.path().join("hicolor/32x32/mimetypes/asset.png"), b"h")
            .expect("hicolor asset");
        fs::write(root.path().join("Adwaita/32x32/mimetypes/asset.png"), b"a")
            .expect("Adwaita asset");
        assert_eq!(
            find_named_icon(root.path(), "asset", 32, Some("hicolor")),
            Some(root.path().join("hicolor/32x32/mimetypes/asset.png"))
        );
    }

    #[test]
    fn production_lookup_uses_injected_empty_data_root_for_generic_fallback() {
        let scratch = tempfile::tempdir().expect("scratch data root");
        let data_dirs = std::env::join_paths([scratch.path()]).expect("single data path");
        let config = ThemeConfig {
            roots: icon_roots_with_system(None, Some(data_dirs.as_os_str()), &[]),
            preferred: None,
        };
        let fallback = generic_fallback();
        let result = icon_for_with_config(
            &IconTarget::Extension(super::super::icon::ExtensionTarget {
                extension: "txt".into(),
            }),
            32,
            &config,
        )
        .expect("GIO content type resolution returns fallback");
        assert_eq!(result.png, fallback.png);
    }

    #[test]
    fn requested_size_prefers_nearest_larger_asset_then_exact_and_scalable() {
        let root = tempfile::tempdir().expect("theme root");
        for size in [16, 32, 48, 64] {
            let directory = root.path().join(format!("{size}x{size}/mimetypes"));
            fs::create_dir_all(&directory).expect("size context");
            fs::write(directory.join("sample.png"), [size as u8]).expect("asset");
        }
        assert!(find_theme_icon(root.path(), "sample", 24)
            .unwrap()
            .ends_with("32x32/mimetypes/sample.png"));
        assert_eq!(
            find_theme_icon(root.path(), "sample", 32),
            Some(root.path().join("32x32/mimetypes/sample.png"))
        );
        assert!(find_theme_icon(root.path(), "sample", 64)
            .unwrap()
            .ends_with("64x64/mimetypes/sample.png"));
        assert!(find_theme_icon(root.path(), "sample", 48)
            .unwrap()
            .ends_with("48x48/mimetypes/sample.png"));
        let scalable = root.path().join("scalable/mimetypes");
        fs::create_dir_all(&scalable).expect("scalable context");
        fs::write(scalable.join("vector.svg"), b"fixture").expect("scalable asset");
        assert_eq!(
            find_theme_icon(root.path(), "vector", 24),
            Some(scalable.join("vector.svg"))
        );
    }

    #[test]
    fn requested_size_falls_back_to_largest_smaller_asset() {
        let root = tempfile::tempdir().expect("theme root");
        for size in [16, 32, 48] {
            let directory = root.path().join(format!("{size}x{size}/mimetypes"));
            fs::create_dir_all(&directory).expect("size context");
            fs::write(directory.join("sample.png"), [size as u8]).expect("asset");
        }
        assert!(find_theme_icon(root.path(), "sample", 64)
            .unwrap()
            .ends_with("48x48/mimetypes/sample.png"));
    }

    #[test]
    fn no_theme_asset_is_a_generic_fallback_for_non_paths() {
        let scratch = tempfile::tempdir().expect("scratch data root");
        let data_dirs = std::env::join_paths([scratch.path()]).expect("single data path");
        let config = ThemeConfig {
            roots: icon_roots_with_system(None, Some(data_dirs.as_os_str()), &[]),
            preferred: None,
        };
        let fallback = generic_fallback();
        let result = icon_for_with_config(
            &IconTarget::Extension(super::super::icon::ExtensionTarget {
                extension: "txt".into(),
            }),
            32,
            &config,
        )
        .expect("GIO content type resolution returns fallback");
        assert_eq!(result.png, fallback.png);
    }

    #[test]
    fn theme_index_resolves_priority_inheritance_and_loose_icons() {
        let root = tempfile::tempdir().expect("theme root");
        let root_path = root.path();
        let custom = root_path.join("Custom");
        fs::create_dir_all(&custom).expect("custom theme");
        fs::write(
            custom.join("index.theme"),
            "[Icon Theme]\nInherits=Parent\n",
        )
        .expect("index");
        let fixtures = [
            custom.join("32x32").join("mimetypes").join("exact.png"),
            custom.join("64x64").join("mimetypes").join("larger.png"),
            custom.join("16x16").join("mimetypes").join("smaller.png"),
            custom.join("scalable").join("mimetypes").join("vector.svg"),
            root_path
                .join("Parent")
                .join("24x24")
                .join("apps")
                .join("inherited.png"),
            root_path
                .join("Adwaita")
                .join("32x32")
                .join("mimetypes")
                .join("exact.png"),
            root_path.join("loose.png"),
        ];
        for fixture in &fixtures {
            fs::create_dir_all(fixture.parent().expect("fixture parent"))
                .expect("fixture directory");
            fs::write(fixture, b"fixture").expect("fixture");
        }
        let index = ThemeIndex::build(&ThemeConfig {
            roots: vec![root_path.to_path_buf()],
            preferred: Some("Custom".into()),
        });
        let resolve = |name: &str, requested: u32| index.resolve(&[name.to_owned()], requested);
        assert_eq!(
            resolve("exact", 32),
            Some(custom.join("32x32").join("mimetypes").join("exact.png"))
        );
        assert_eq!(
            resolve("exact", 24),
            Some(custom.join("32x32").join("mimetypes").join("exact.png"))
        );
        assert_eq!(
            resolve("larger", 24),
            Some(custom.join("64x64").join("mimetypes").join("larger.png"))
        );
        assert_eq!(
            resolve("smaller", 64),
            Some(custom.join("16x16").join("mimetypes").join("smaller.png"))
        );
        assert_eq!(
            resolve("vector", 32),
            Some(custom.join("scalable").join("mimetypes").join("vector.svg"))
        );
        assert_eq!(
            resolve("inherited", 24),
            Some(
                root_path
                    .join("Parent")
                    .join("24x24")
                    .join("apps")
                    .join("inherited.png")
            )
        );
        assert_eq!(resolve("loose", 32), Some(root_path.join("loose.png")));
        assert_eq!(resolve("unknown", 32), None);
    }

    #[test]
    fn theme_index_resolve_reads_no_disk_after_build() {
        let root = tempfile::tempdir().expect("theme root");
        let icon = root
            .path()
            .join("Cached")
            .join("32x32")
            .join("mimetypes")
            .join("cached.png");
        fs::create_dir_all(icon.parent().expect("icon parent")).expect("icon directory");
        fs::write(&icon, b"fixture").expect("icon");
        let index = ThemeIndex::build(&ThemeConfig {
            roots: vec![root.path().to_path_buf()],
            preferred: Some("Cached".into()),
        });
        fs::remove_file(&icon).expect("remove icon");
        assert_eq!(index.resolve(&["cached".to_owned()], 32), Some(icon));
    }

    #[test]
    fn theme_index_resolves_in_memory_after_files_change_and_reuses_cache() {
        let root = tempfile::tempdir().expect("theme root");
        let root_path = root.path();
        let custom = root_path.join("Custom");
        let exact = custom.join("32x32").join("mimetypes").join("app-x.png");
        let inherited = root_path
            .join("Parent")
            .join("48x48")
            .join("mimetypes")
            .join("app-y.png");
        let scalable = custom.join("scalable").join("apps").join("app-z.svg");
        let loose = root_path.join("loose.png");
        for fixture in [&exact, &inherited, &scalable, &loose] {
            fs::create_dir_all(fixture.parent().expect("fixture parent"))
                .expect("fixture directory");
            fs::write(fixture, b"fixture").expect("fixture");
        }
        fs::write(
            custom.join("index.theme"),
            "[Icon Theme]\nInherits=Parent\n",
        )
        .expect("index");
        let index = ThemeIndex::build(&ThemeConfig {
            roots: vec![root_path.to_path_buf()],
            preferred: Some("Custom".into()),
        });
        assert_eq!(
            index.resolve(&["app-x".to_owned()], 32),
            Some(exact.clone())
        );
        assert_eq!(index.resolve(&["app-y".to_owned()], 32), Some(inherited));
        assert_eq!(index.resolve(&["app-z".to_owned()], 32), Some(scalable));
        assert_eq!(index.resolve(&["loose".to_owned()], 32), Some(loose));
        assert_eq!(index.resolve(&["missing".to_owned()], 32), None);
        fs::remove_file(&exact).expect("remove exact icon");
        assert_eq!(index.resolve(&["app-x".to_owned()], 32), Some(exact));
        let backend = LinuxBackend::new();
        assert!(std::ptr::eq(backend.theme_index(), backend.theme_index()));
    }

    #[test]
    fn linux_backend_caches_theme_index_across_render_calls() {
        let root = tempfile::tempdir().expect("icon root");
        let loose = root.path().join("text-x-generic.png");
        fs::write(&loose, include_bytes!("generic.png")).expect("fixture icon");
        let index = ThemeIndex::build(&ThemeConfig {
            roots: vec![root.path().to_path_buf()],
            preferred: None,
        });
        let mut backend = LinuxBackend::new();
        backend
            .index
            .set(index)
            .ok()
            .expect("pre-filled theme index cache");
        let cached = backend.theme_index() as *const ThemeIndex;
        let result = backend
            .render(
                &IconTarget::Kind(super::super::icon::KindTarget {
                    kind: IconKind::File,
                }),
                16,
            )
            .expect("rendered icon");
        assert_eq!((result.width, result.height), (16, 16));
        assert_ne!(result.png, generic_fallback().png);
        fs::remove_file(&loose).expect("remove loose icon");
        assert_eq!(backend.theme_index() as *const ThemeIndex, cached);
        assert_eq!(
            backend
                .theme_index()
                .resolve(&["text-x-generic".to_owned()], 16),
            Some(loose)
        );
    }
}

fn pixbuf_to_rgba(pixbuf: &Pixbuf) -> Result<Vec<u8>, alef_core::AlefError> {
    let channels =
        usize::try_from(pixbuf.n_channels()).map_err(|_| internal("invalid pixbuf channels"))?;
    if channels != 3 && channels != 4 {
        return Err(internal("unexpected pixbuf channel count"));
    }
    let width = usize::try_from(pixbuf.width()).map_err(|_| internal("invalid pixbuf width"))?;
    let height = usize::try_from(pixbuf.height()).map_err(|_| internal("invalid pixbuf height"))?;
    let stride =
        usize::try_from(pixbuf.rowstride()).map_err(|_| internal("invalid pixbuf rowstride"))?;
    let bytes = pixbuf.read_pixel_bytes();
    let raw = bytes.as_ref();
    pixbuf_bytes_to_rgba(raw, width, height, channels, stride)
}

fn pixbuf_bytes_to_rgba(
    raw: &[u8],
    width: usize,
    height: usize,
    channels: usize,
    stride: usize,
) -> Result<Vec<u8>, alef_core::AlefError> {
    if width == 0 || height == 0 {
        return Err(internal("empty pixbuf dimensions"));
    }
    if channels != 3 && channels != 4 {
        return Err(internal("unexpected pixbuf channel count"));
    }
    let minimum_stride = width
        .checked_mul(channels)
        .ok_or_else(|| internal("pixbuf row overflow"))?;
    if stride < minimum_stride {
        return Err(internal("truncated pixbuf pixels"));
    }
    let required_len = (height - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(minimum_stride))
        .ok_or_else(|| internal("pixbuf dimensions overflow"))?;
    if raw.len() < required_len {
        return Err(internal("truncated pixbuf pixels"));
    }
    let pixel_len = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| internal("pixbuf dimensions overflow"))?;
    let mut rgba = Vec::with_capacity(pixel_len);
    for y in 0..height {
        let start = y * stride;
        let row_len = width
            .checked_mul(channels)
            .ok_or_else(|| internal("pixbuf row overflow"))?;
        let row_end = start
            .checked_add(row_len)
            .ok_or_else(|| internal("pixbuf row overflow"))?;
        let row = raw
            .get(start..row_end)
            .ok_or_else(|| internal("truncated pixbuf pixels"))?;
        for pixel in row.chunks_exact(channels) {
            rgba.extend_from_slice(&pixel[..3]);
            rgba.push(if channels == 4 { pixel[3] } else { 255 });
        }
    }
    Ok(rgba)
}

fn invalid(message: impl Into<String>) -> alef_core::AlefError {
    alef_core::AlefError::new(alef_core::ErrorCode::InvalidArgument, message)
}

fn internal(error: impl std::fmt::Display) -> alef_core::AlefError {
    alef_core::AlefError::new(
        alef_core::ErrorCode::Internal,
        format!("shell.fileIcon: {error}"),
    )
}
