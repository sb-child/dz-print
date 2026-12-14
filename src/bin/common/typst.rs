// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Typst world、编译和渲染，`dzprint_typst` 和 `dzserver` 共用。
//!
//! 这里把文档的文件访问限制在 `root` 内：
//!
//! - Typst 的 `VirtualPath` 本身会把 `/` 当成 project root，`..` 逃逸直接报错；
//! - 解包只接受普通文件和目录，拒绝符号链接 / 硬链接；
//! - 读取前对解析出的真实路径做 `canonicalize`，再检查是否仍在 `root` 内。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, anyhow, bail, ensure};
use chrono::{Datelike as _, Local};
use dz_print::{
    bitmap::Bitmap,
    command::settings::{DarknessSetting, GapTypeSetting, SpeedSetting},
    planner::print::RleMode,
    raster::{DitherMode, from_pixmap_over_white},
};
use tiny_skia::Pixmap;
use tracing::{info, warn};
use typst::{
    Library, LibraryExt as _, World,
    diag::{FileError, FileResult},
    foundations::{Bytes, Datetime, Dict, Label, Selector, Value},
    introspection::Introspector as _,
    layout::{Abs, Length},
    syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot, package::PackageSpec},
    text::{Font, FontBook},
    utils::{LazyHash, PicoStr},
};
use typst_layout::PagedDocument;
use typst_render::RenderOptions;

use super::{PrintArgs, parse_darkness, parse_gap_length, parse_gap_type, parse_speed};

/// Typst 包缓存和单 job 解包共用的解包上限。
pub const MAX_EXTRACT_BYTES: u64 = 64 * 1024 * 1024;

/// 内置字体 + 额外字体。
#[derive(Clone)]
pub struct FontSet {
    pub fonts: Vec<Font>,
    pub book: FontBook,
}

/// 一个文档的 Typst world。
pub struct TypstWorld {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    main: FileId,
    main_source: String,
    root: PathBuf,
    fonts: Vec<Font>,
    package_cache: PathBuf,
}

impl TypstWorld {
    /// `root` 是文档目录，`main` 必须是 root 内的普通文件。
    pub fn new(
        root: impl AsRef<Path>,
        main: impl AsRef<Path>,
        fonts: Vec<Font>,
        book: FontBook,
        inputs: Dict,
        package_cache: impl AsRef<Path>,
    ) -> anyhow::Result<Self> {
        let root = root
            .as_ref()
            .canonicalize()
            .with_context(|| format!("找不到文档目录 {}", root.as_ref().display()))?;

        let main_path = main.as_ref();
        let meta = std::fs::symlink_metadata(main_path)
            .with_context(|| format!("找不到主文档 {}", main_path.display()))?;
        ensure!(
            meta.file_type().is_file(),
            "主文档 {} 必须是普通文件，不能是符号链接",
            main_path.display()
        );

        let main_path = main_path
            .canonicalize()
            .with_context(|| format!("解析主文档路径 {} 失败", main_path.display()))?;
        ensure!(
            main_path.starts_with(&root),
            "主文档 {} 不在根目录 {} 内",
            main_path.display(),
            root.display()
        );

        let main_source = std::fs::read_to_string(&main_path)
            .with_context(|| format!("读取主文档 {} 失败", main_path.display()))?;
        let filename = main_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let vpath = VirtualPath::new(format!("/{filename}"))
            .map_err(|error| anyhow!("Typst 路径 `/{filename}` 无效: {error:?}"))?;
        let main = FileId::unique(RootedPath::new(VirtualRoot::Project, vpath));

        let package_cache = package_cache.as_ref().to_path_buf();
        std::fs::create_dir_all(&package_cache)
            .with_context(|| format!("创建 Typst 包缓存目录 {} 失败", package_cache.display()))?;
        let package_cache = package_cache
            .canonicalize()
            .with_context(|| format!("解析包缓存目录 {} 失败", package_cache.display()))?;

        Ok(Self {
            library: LazyHash::new(Library::builder().with_inputs(inputs).build()),
            book: LazyHash::new(book),
            main,
            main_source,
            root,
            fonts,
            package_cache,
        })
    }

    fn resolve_id(&self, id: FileId) -> FileResult<PathBuf> {
        if id == self.main {
            return Err(FileError::Other(Some("main file is virtual".into())));
        }

        match id.root() {
            VirtualRoot::Project => resolve_under(&self.root, id.vpath()),
            VirtualRoot::Package(package) => {
                let dir = prepare_package(package, &self.package_cache)?;
                let dir = dir
                    .canonicalize()
                    .map_err(|error| FileError::from_io(error, &dir))?;
                if !dir.starts_with(&self.package_cache) {
                    return Err(FileError::AccessDenied);
                }
                resolve_under(&dir, id.vpath())
            }
        }
    }
}

fn resolve_under(root: &Path, vpath: &VirtualPath) -> FileResult<PathBuf> {
    let path = vpath.realize(root).map_err(FileError::Realize)?;
    let real = path
        .canonicalize()
        .map_err(|error| FileError::from_io(error, &path))?;
    if !real.starts_with(root) {
        return Err(FileError::AccessDenied);
    }
    Ok(real)
}

impl World for TypstWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main {
            return Ok(Source::new(id, self.main_source.clone()));
        }
        let path = self.resolve_id(id)?;
        let content = std::fs::read_to_string(&path).map_err(|e| FileError::from_io(e, &path))?;
        Ok(Source::new(id, content))
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id == self.main {
            return Ok(Bytes::new(self.main_source.clone()));
        }
        let path = self.resolve_id(id)?;
        let content = std::fs::read(&path).map_err(|e| FileError::from_io(e, &path))?;
        Ok(Bytes::new(content))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<typst::foundations::Duration>) -> Option<Datetime> {
        let now = Local::now();
        Datetime::from_ymd(now.year(), now.month() as u8, now.day() as u8)
    }
}

/// 构造通过 `sys.inputs` 暴露给文档的打印头参数。
///
/// 三个键一定同时存在：`head_dots`（int）、`dpi`（int）和 `head_width`
/// （length，打印头物理宽度）。`dpi` 无效时直接返回错误，不会注入半套参数。
pub fn printer_inputs(head_dots: u16, dpi: Option<u16>) -> anyhow::Result<Dict> {
    let dpi = dpi
        .filter(|dpi| *dpi != 0)
        .ok_or_else(|| anyhow!("无法确定打印头 DPI，无法计算打印头宽度"))?;
    ensure!(head_dots > 0, "打印头点数为 0，无法计算打印头宽度");

    let head_width_mm = f64::from(head_dots) / f64::from(dpi) * 25.4;
    let mut inputs = Dict::new();
    inputs.insert("head_dots".into(), Value::Int(i64::from(head_dots)));
    inputs.insert("dpi".into(), Value::Int(i64::from(dpi)));
    inputs.insert(
        "head_width".into(),
        Value::Length(Length::from(Abs::mm(head_width_mm))),
    );
    Ok(inputs)
}

pub fn compile(world: &TypstWorld) -> anyhow::Result<PagedDocument> {
    let warned = typst::compile::<PagedDocument>(world);
    for warning in &warned.warnings {
        warn!("Typst: {}", warning.message);
    }
    warned.output.map_err(|errors| {
        let details: Vec<String> = errors
            .iter()
            .map(|error| {
                let hints: Vec<String> = error
                    .hints
                    .iter()
                    .map(|hint| format!("  hint: {}", hint.v))
                    .collect();
                if hints.is_empty() {
                    format!("- {}", error.message)
                } else {
                    format!("- {}\n{}", error.message, hints.join("\n"))
                }
            })
            .collect();
        anyhow!("Typst 编译失败：\n{}", details.join("\n"))
    })
}

/// 由页面实际宽度算出 `pixel_per_pt`，让页面铺满打印头。
pub fn render_page(page: &typst_layout::Page, dots: u16) -> anyhow::Result<Pixmap> {
    let width_pt = page.frame.size().x.to_pt();
    if !(width_pt.is_finite() && width_pt > 0.0) {
        bail!("页面宽度 {width_pt}pt 无效，无法渲染");
    }

    let dots_f = f64::from(dots);
    let options = |scale: f64| RenderOptions {
        pixel_per_pt: scale.into(),
        ..Default::default()
    };

    let mut pixmap = typst_render::render(page, &options(dots_f / width_pt));
    // 四舍五入偶尔多出 1 个像素，超出打印头时退一点再渲染一次。
    if pixmap.width() > u32::from(dots) {
        pixmap = typst_render::render(page, &options((dots_f - 1.0) / width_pt));
    }
    Ok(pixmap)
}

/// 把 Typst 页面渲染成位图。
pub fn render_bitmap(
    page: &typst_layout::Page,
    dots: u16,
    dither: DitherMode,
) -> anyhow::Result<Bitmap> {
    let pixmap = render_page(page, dots)?;
    Ok(from_pixmap_over_white(&pixmap, dither)?)
}

/// 加载内置 Unifont 和 `extra` 指定的字体。
pub fn load_fonts(extra: &[PathBuf]) -> anyhow::Result<FontSet> {
    let mut fonts = Vec::new();
    let mut book = FontBook::new();

    for bytes in [
        &include_bytes!("../../asset/unifont-16.0.04.ttf")[..],
        &include_bytes!("../../asset/UnifontExMono.ttf")[..],
    ] {
        push_font(Bytes::new(bytes), &mut fonts, &mut book)?;
    }

    for path in extra {
        let data =
            std::fs::read(path).with_context(|| format!("读取字体 {} 失败", path.display()))?;
        push_font(Bytes::new(data), &mut fonts, &mut book)
            .with_context(|| format!("加载字体 {} 失败", path.display()))?;
    }

    Ok(FontSet { fonts, book })
}

fn push_font(bytes: Bytes, fonts: &mut Vec<Font>, book: &mut FontBook) -> anyhow::Result<()> {
    let font = Font::new(bytes, 0).ok_or_else(|| anyhow!("不是可用的字体文件"))?;
    book.push(font.info().clone());
    fonts.push(font);
    Ok(())
}

fn prepare_package(pkg: &PackageSpec, cache_dir: &Path) -> FileResult<PathBuf> {
    let package_dir = cache_dir.join(format!(
        "{}__{}__{}",
        pkg.namespace.as_str(),
        pkg.name.as_str(),
        pkg.version,
    ));
    if package_dir.exists() {
        return Ok(package_dir);
    }
    if pkg.namespace != "preview" {
        return Err(FileError::NotFound(PathBuf::from(format!(
            "@{}/{} version {}",
            pkg.namespace, pkg.name, pkg.version
        ))));
    }

    let url = format!(
        "https://packages.typst.org/preview/{}-{}.tar.gz",
        pkg.name, pkg.version
    );
    info!("downloading Typst package: {url}");
    let response = ureq::get(&url)
        .call()
        .map_err(|e| FileError::Other(Some(format!("下载 {url} 失败: {e}").into())))?;
    let mut body = response.into_body();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(body.as_reader()));

    // 并发下载同一个包时不能共用一个临时目录；用随机目录再原子 rename。
    let downloading = tempfile::Builder::new()
        .prefix(".downloading-")
        .tempdir_in(cache_dir)
        .map_err(|e| FileError::from_io(e, cache_dir))?;
    extract_archive(&mut archive, downloading.path(), MAX_EXTRACT_BYTES)
        .map_err(|e| FileError::Other(Some(format!("解压 {url} 失败: {e}").into())))?;

    let downloading = downloading.keep();
    match std::fs::rename(&downloading, &package_dir) {
        Ok(()) => {}
        Err(_error) if package_dir.exists() => {
            let _ = std::fs::remove_dir_all(&downloading);
        }
        Err(error) => return Err(FileError::from_io(error, &package_dir)),
    }
    Ok(package_dir)
}

/// 安全解包：只接受普通文件和目录，拒绝路径逃逸和符号链接。
pub fn extract_archive<R: std::io::Read>(
    archive: &mut tar::Archive<R>,
    root: &Path,
    max_bytes: u64,
) -> anyhow::Result<()> {
    let mut total = 0u64;

    for entry in archive.entries().context("读取 tar 条目失败")? {
        let mut entry = entry.context("读取 tar 条目失败")?;
        let path = entry.path().context("读取 tar 路径失败")?.into_owned();

        ensure!(
            path.is_relative(),
            "tar 条目 `{}` 是绝对路径",
            path.display()
        );
        ensure!(
            !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "tar 条目 `{}` 包含 `..`",
            path.display()
        );

        let kind = entry.header().entry_type();
        ensure!(
            matches!(kind, tar::EntryType::Regular | tar::EntryType::Directory),
            "tar 条目 `{}` 的类型 {:?} 不受支持",
            path.display(),
            kind
        );

        total = total
            .checked_add(entry.header().size().context("读取 tar 条目大小失败")?)
            .context("tar 解包大小溢出")?;
        ensure!(total <= max_bytes, "tar 解包后超过 {} 字节", max_bytes);

        ensure!(
            entry.unpack_in(root).context("解包 tar 条目失败")?,
            "tar 条目 `{}` 试图逃出解包目录",
            path.display()
        );
    }

    Ok(())
}

pub const SETTINGS_LABEL: &str = "print-settings";

/// 一页的 `<print-settings>` 覆盖项。覆盖是粘性的，调用方按页顺序 `apply_to`。
#[derive(Debug, Clone, Default)]
pub struct PageSettings {
    pub gap_type: Option<GapTypeSetting>,
    pub gap_length: Option<u32>,
    pub darkness: Option<DarknessSetting>,
    pub speed: Option<SpeedSetting>,
    pub raster: Option<DitherMode>,
    pub rle: Option<RleMode>,
}

impl PageSettings {
    pub fn apply_to(&self, args: &mut PrintArgs) {
        if let Some(gap_type) = self.gap_type {
            args.gap_type = Some(gap_type);
        }
        if let Some(gap_length) = self.gap_length {
            args.gap_length = Some(gap_length);
        }
        if let Some(darkness) = self.darkness {
            args.darkness = Some(darkness);
        }
        if let Some(speed) = self.speed {
            args.speed = Some(speed);
        }
        if let Some(raster) = self.raster {
            args.raster = raster.into();
        }
        if let Some(rle) = self.rle {
            args.rle = rle.into();
        }
    }

    pub(crate) fn apply_dict(&mut self, dict: &Dict, page: usize) -> anyhow::Result<()> {
        for (key, value) in dict.iter() {
            let name = key.as_str();
            match name {
                "paper" | "gap-type" => {
                    self.gap_type = Some(parse_gap_type(&string(value, page, name)?).map_err(
                        |error| anyhow!("第 {page} 页 <print-settings> 的 `{name}`: {error}"),
                    )?);
                }
                "gap" | "gap-length" => {
                    self.gap_length = Some(gap_length(value, page)?);
                }
                "darkness" => {
                    self.darkness = Some(darkness(value, page)?);
                }
                "speed" => {
                    self.speed = Some(speed(value, page)?);
                }
                "raster" => {
                    let raw = string(value, page, name)?;
                    self.raster = Some(parse_raster(&raw).ok_or_else(|| {
                        anyhow!(
                            "第 {page} 页 <print-settings> 的 `raster`: 未知取值 `{raw}`，\
                             可选 floyd-steinberg / threshold"
                        )
                    })?);
                }
                "rle" => {
                    let raw = string(value, page, name)?;
                    self.rle = Some(parse_rle(&raw).ok_or_else(|| {
                        anyhow!(
                            "第 {page} 页 <print-settings> 的 `rle`: 未知取值 `{raw}`，\
                             可选 off / byte / bits4 / bits5 / bits6 / bits4x / bits5x / bits6x"
                        )
                    })?);
                }
                other => bail!(
                    "第 {page} 页 <print-settings> 有未知字段 `{other}`，\
                     可用 gap-type / gap / darkness / speed / raster / rle"
                ),
            }
        }
        Ok(())
    }
}

fn string(value: &Value, page: usize, key: &str) -> anyhow::Result<String> {
    match value {
        Value::Str(raw) => Ok(raw.as_str().to_owned()),
        other => bail!("第 {page} 页 <print-settings> 的 `{key}` 应该是字符串，实际是 {other:?}"),
    }
}

/// `gap` 数值按 mm 解释；字符串走和命令行一样的解析。
fn gap_length(value: &Value, page: usize) -> anyhow::Result<u32> {
    let mm = match value {
        Value::Int(mm) => *mm as f64,
        Value::Float(mm) => *mm,
        Value::Str(raw) => {
            return parse_gap_length(raw.as_str())
                .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `gap`: {error}"));
        }
        other => bail!(
            "第 {page} 页 <print-settings> 的 `gap` 应该是数值（mm）或字符串，实际是 {other:?}"
        ),
    };
    parse_gap_length(&mm.to_string())
        .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `gap`: {error}"))
}

fn darkness(value: &Value, page: usize) -> anyhow::Result<DarknessSetting> {
    let raw = match value {
        Value::Int(raw) => {
            let raw = u8::try_from(*raw)
                .map_err(|_| anyhow!("第 {page} 页 <print-settings> 的 `darkness` 超出 1..=15"))?;
            DarknessSetting::from_user(raw)
                .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `darkness`: {error}"))?
        }
        Value::Str(raw) => parse_darkness(raw.as_str())
            .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `darkness`: {error}"))?,
        other => bail!(
            "第 {page} 页 <print-settings> 的 `darkness` 应该是整数或字符串，实际是 {other:?}"
        ),
    };
    Ok(raw)
}

fn speed(value: &Value, page: usize) -> anyhow::Result<SpeedSetting> {
    let raw = match value {
        Value::Int(raw) => {
            let raw = u8::try_from(*raw)
                .map_err(|_| anyhow!("第 {page} 页 <print-settings> 的 `speed` 超出 1..=5"))?;
            SpeedSetting::from_user(raw)
                .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `speed`: {error}"))?
        }
        Value::Str(raw) => parse_speed(raw.as_str())
            .map_err(|error| anyhow!("第 {page} 页 <print-settings> 的 `speed`: {error}"))?,
        other => {
            bail!("第 {page} 页 <print-settings> 的 `speed` 应该是整数或字符串，实际是 {other:?}")
        }
    };
    Ok(raw)
}

fn parse_raster(raw: &str) -> Option<DitherMode> {
    match raw.to_ascii_lowercase().as_str() {
        "floyd-steinberg" | "floyd" | "fs" => Some(DitherMode::FloydSteinberg),
        "threshold" | "none" => Some(DitherMode::Threshold),
        _ => None,
    }
}

fn parse_rle(raw: &str) -> Option<RleMode> {
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" => Some(RleMode::Off),
        "byte" => Some(RleMode::Byte),
        "bits4" => Some(RleMode::Bits4),
        "bits5" => Some(RleMode::Bits5),
        "bits6" => Some(RleMode::Bits6),
        "bits4x" => Some(RleMode::Bits4XOnly),
        "bits5x" => Some(RleMode::Bits5XOnly),
        "bits6x" => Some(RleMode::Bits6XOnly),
        _ => None,
    }
}

/// 从文档里收集每页的 `<print-settings>`。
///
/// 同一页出现多个 `metadata` 时按出现顺序合并，后者覆盖前者。
pub fn page_settings(doc: &PagedDocument) -> anyhow::Result<HashMap<usize, PageSettings>> {
    let Some(label) = Label::new(PicoStr::intern(SETTINGS_LABEL)) else {
        return Ok(HashMap::new());
    };
    let selector = Selector::Label(label);
    let introspector = doc.introspector();

    let mut overrides: HashMap<usize, PageSettings> = HashMap::new();
    for content in introspector.query(&selector) {
        let Some(location) = content.location() else {
            continue;
        };
        let Some(page) = introspector.page(location) else {
            continue;
        };
        let page = page.get();

        let value = content.get_by_name("value").map_err(|error| {
            anyhow!("第 {page} 页 <{SETTINGS_LABEL}> 无法读取 value: {error:?}")
        })?;
        let Value::Dict(dict) = value else {
            bail!(
                "第 {page} 页 <{SETTINGS_LABEL}> 必须是字典，\
                 例如 #metadata((gap: 2.5)) <{SETTINGS_LABEL}>"
            );
        };
        overrides.entry(page).or_default().apply_dict(&dict, page)?;
    }
    Ok(overrides)
}

#[cfg(test)]
mod tests {
    use super::*;
    use typst::syntax::{RootedPath, VirtualPath, VirtualRoot};

    fn font_set() -> FontSet {
        load_fonts(&[]).unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn symlink_cannot_escape_root() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main.typ");
        std::fs::write(&main, "hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.path().join("evil")).unwrap();

        let cache = tempfile::tempdir().unwrap();
        let fonts = font_set();
        let world = TypstWorld::new(
            root.path(),
            &main,
            fonts.fonts,
            fonts.book,
            Dict::new(),
            cache.path(),
        )
        .unwrap();

        let vpath = VirtualPath::new("/evil").unwrap();
        let id = FileId::unique(RootedPath::new(VirtualRoot::Project, vpath));
        assert!(matches!(world.file(id), Err(FileError::AccessDenied)));
    }

    #[test]
    fn printer_inputs_require_valid_dpi() {
        assert!(printer_inputs(576, None).is_err());
        assert!(printer_inputs(576, Some(0)).is_err());
        assert!(printer_inputs(0, Some(300)).is_err());
    }

    #[test]
    fn printer_inputs_expose_head_width() {
        let inputs = printer_inputs(576, Some(300)).unwrap();
        assert!(matches!(inputs.get("head_dots").unwrap(), Value::Int(576)));
        assert!(matches!(inputs.get("dpi").unwrap(), Value::Int(300)));

        let Value::Length(width) = inputs.get("head_width").unwrap() else {
            panic!("head_width 不是 length");
        };
        assert!((width.abs.to_mm() - 48.768).abs() < 0.001);
    }

    #[test]
    fn extract_rejects_symlink_entries() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        builder
            .append_link(&mut header, "evil", "/etc/passwd")
            .unwrap();
        let data = builder.into_inner().unwrap();

        let root = tempfile::tempdir().unwrap();
        let mut archive = tar::Archive::new(std::io::Cursor::new(data));
        let error = extract_archive(&mut archive, root.path(), MAX_EXTRACT_BYTES).unwrap_err();
        assert!(error.to_string().contains("不受支持"), "{error}");
        assert!(!root.path().join("evil").exists());
    }

    #[test]
    fn extract_accepts_regular_files() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(5);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "main.typ", &b"hello"[..])
            .unwrap();
        let data = builder.into_inner().unwrap();

        let root = tempfile::tempdir().unwrap();
        let mut archive = tar::Archive::new(std::io::Cursor::new(data));
        extract_archive(&mut archive, root.path(), MAX_EXTRACT_BYTES).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("main.typ")).unwrap(),
            b"hello"
        );
    }
}
