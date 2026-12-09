//! Drawing a file: standard programs, unmodified, each in its own confined process with a time
//! limit, and nothing else. The commands come from Thumbelina (Apache-2.0,
//! <https://hub.docker.com/r/sciactive/thumbelina>), except 3D, which F3D draws on the GPU.
//! Every recipe leaves `page.png` in the job's folder, and one last step makes both pictures.
use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{io::AsyncReadExt as _, sync::Semaphore};

use crate::model_inputs::{Input, SCANNER};

/// The picture every recipe leaves in the job's folder.
const PAGE: &str = "page.png";
/// The side a page is drawn at, and at most the large picture's.
const LARGE_SIDE: u32 = 1280;
/// The small picture's side.
const SMALL_SIDE: u32 = 480;
/// The pictures' quality.
const QUALITY: &str = "78";
/// The finished pictures in the job's folder.
pub const SMALL: &str = "small.webp";
pub const LARGE: &str = "large.webp";
/// The longest a document may take to convert.
const CONVERT_TIMEOUT: Duration = Duration::from_secs(90);
/// The longest any other step may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a failed step's error output a log line holds.
const MAX_LOGGED_ERROR: usize = 512;

/// A file name's extension, in lowercase.
fn extension(name: &str) -> Option<String> {
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
}

/// Whether a file is a USD stage, which the USD server draws.
pub fn is_stage(name: &str) -> bool {
    matches!(
        extension(name).as_deref(),
        Some("usd" | "usda" | "usdc" | "usdz")
    )
}

pub(crate) fn is_package(name: &str) -> bool {
    extension(name).as_deref() == Some("usdz")
}

pub(crate) fn model_picture_version(name: &str) -> Option<&'static str> {
    match extension(name).as_deref() {
        Some("ply") => Some("ply-direct-color"),
        Some("fbx") => Some("fbx-ascii-importer"),
        _ => None,
    }
}

const MODEL_HEADER_MAX: u64 = 64 * 1024;

fn model_header_options(format: &str, header: &[u8]) -> Vec<OsString> {
    match format {
        "ply" => ply_colors(header).map_or_else(Vec::new, |(field, array)| {
            vec![
                "--coloring-mode=direct".into(),
                format!("--coloring-field={field}").into(),
                format!("--coloring-array={array}").into(),
            ]
        }),
        // The pinned F3D reader's sniff checks binary magic even when selected explicitly.
        "fbx" if ascii_fbx(header) => {
            vec!["--force-reader=FBX".into(), "--skip-content-check".into()]
        }
        _ => Vec::new(),
    }
}

fn ascii_fbx(header: &[u8]) -> bool {
    let Ok(header) = std::str::from_utf8(header) else {
        return false;
    };
    if header.as_bytes().contains(&0) {
        return false;
    }
    let mut has_extension = false;
    for line in header.lines().map(str::trim) {
        if line.starts_with("FBXHeaderExtension:") {
            has_extension = true;
        } else if has_extension && let Some(value) = line.strip_prefix("FBXVersion:") {
            return value
                .trim()
                .parse::<u32>()
                .is_ok_and(|number| (1000..=9999).contains(&number));
        }
    }
    false
}

fn ply_colors(header: &[u8]) -> Option<(&'static str, &'static str)> {
    let mut lines = header.split(|&byte| byte == b'\n');
    if !matches!(lines.next()?, b"ply" | b"ply\r") {
        return None;
    }
    let mut current = "";
    let mut vertex = 0;
    let mut face = 0;
    for line in lines {
        let line = std::str::from_utf8(line).ok()?;
        let mut fields = line.split_ascii_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some("end_header"), None, None) => {
                let field = |mask| match mask {
                    7 => Some("RGB"),
                    15 => Some("RGBA"),
                    _ => None,
                };
                return field(vertex)
                    .map(|array| ("points", array))
                    .or_else(|| field(face).map(|array| ("cells", array)));
            }
            (Some("element"), Some(name), Some(_)) => current = name,
            (Some("property"), Some(kind), Some(property)) if kind != "list" => {
                let flag = match property {
                    "red" => 1,
                    "green" => 2,
                    "blue" => 4,
                    "alpha" => 8,
                    _ => continue,
                };
                match current {
                    "vertex" => vertex |= flag,
                    "face" => face |= flag,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    None
}

/// How a file is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recipe {
    Image,
    Vector,
    Video,
    Audio,
    Pdf,
    /// Anything LibreOffice opens, as what it is.
    Office,
    /// Text LibreOffice reads as plain text.
    Text,
    Model,
}

impl Recipe {
    /// The recipe for a file called `name`, or none when nothing here reads it.
    pub fn of(name: &str, media_type: Option<&str>) -> Option<Self> {
        match extension(name).as_deref() {
            Some("svg") => Some(Self::Vector),
            Some("pdf") => Some(Self::Pdf),
            Some(
                "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "csv" | "tsv" | "ppt"
                | "pptx" | "odp" | "html" | "htm" | "xhtml",
            ) => Some(Self::Office),
            Some(
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif"
                | "avif" | "ico" | "psd" | "tga" | "exr" | "hdr" | "jp2",
            ) => Some(Self::Image),
            Some(
                "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi" | "wmv" | "flv" | "mpg" | "mpeg"
                | "ogv" | "3gp",
            ) => Some(Self::Video),
            Some(
                "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "opus" | "wma" | "aiff",
            ) => Some(Self::Audio),
            Some(
                "glb" | "gltf" | "fbx" | "obj" | "stl" | "ply" | "dae" | "3ds" | "off" | "step"
                | "stp" | "iges" | "igs" | "brep" | "3mf" | "dxf" | "abc" | "wrl" | "vrml" | "ifc"
                | "drc" | "pts",
            ) => Some(Self::Model),
            Some(
                "md" | "markdown" | "txt" | "log" | "json" | "yaml" | "yml" | "toml" | "xml" | "rs"
                | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp" | "go" | "java"
                | "sh" | "css" | "sql",
            ) => Some(Self::Text),
            _ => match media_type? {
                "application/pdf" => Some(Self::Pdf),
                "image/svg+xml" => Some(Self::Vector),
                media if media.starts_with("image/") => Some(Self::Image),
                media if media.starts_with("video/") => Some(Self::Video),
                media if media.starts_with("audio/") => Some(Self::Audio),
                media if media.starts_with("text/") => Some(Self::Text),
                _ => None,
            },
        }
    }

    /// Whether a frame can be read from a file's two ends, so a large one is not read whole.
    pub fn reads_from_ends(self) -> bool {
        matches!(self, Self::Video | Self::Audio)
    }

    /// What the job's input is called. Its name is never the person's, so that no program reads
    /// one as an option or a format's prefix, and its extension is what the program goes by.
    pub fn input_name(self, name: &str, media_type: Option<&str>) -> String {
        if self == Self::Text {
            return "input.txt".to_owned();
        }
        let extension = extension(name).filter(|extension| {
            !extension.is_empty()
                && extension.len() <= 8
                && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        let extension = extension.or_else(|| {
            match media_type? {
                "application/pdf" => Some("pdf"),
                "image/png" => Some("png"),
                "image/jpeg" => Some("jpg"),
                "image/webp" => Some("webp"),
                "video/mp4" => Some("mp4"),
                _ => None,
            }
            .map(str::to_owned)
        });
        extension.map_or_else(
            || "input".to_owned(),
            |extension| format!("input.{extension}"),
        )
    }
}

/// What a step may reach beyond its job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Job,
    Gpu,
    /// `/tmp` too, for LibreOffice's pipe. Only one such step runs at a time, so that no two can
    /// reach each other through theirs.
    Tmp,
}

/// The confined steps of drawing files.
#[derive(Clone)]
pub struct Renderer {
    /// This program, whose `confine` subcommand starts each step.
    program: PathBuf,
    /// One LibreOffice at a time.
    office: Arc<Semaphore>,
}

impl Renderer {
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            office: Arc::new(Semaphore::new(1)),
        }
    }

    pub(crate) async fn inputs(
        &self,
        job: &Path,
        input: &Path,
        index: usize,
    ) -> anyhow::Result<Vec<Input>> {
        let output = job.join(format!("model-inputs-{index}.json"));
        self.step(
            job,
            Reach::Job,
            SCANNER,
            &[input.into(), (&output).into()],
            STEP_TIMEOUT,
        )
        .await?;
        Ok(serde_json::from_slice(&tokio::fs::read(output).await?)?)
    }

    /// Draws `input`, in the folder `job`, into its two pictures.
    /// Give F3D its texture base without changing the repository's authored material.
    pub(crate) async fn rebase_material(
        &self,
        job: &Path,
        input: &Path,
        replacements: &BTreeMap<String, String>,
        index: usize,
    ) -> anyhow::Result<()> {
        let mapping = job.join(format!("material-paths-{index}.json"));
        let output = job.join(format!("material-{index}.mtl"));
        tokio::fs::write(&mapping, serde_json::to_vec(replacements)?).await?;
        self.step(
            job,
            Reach::Job,
            SCANNER,
            &[input.into(), (&mapping).into(), (&output).into()],
            STEP_TIMEOUT,
        )
        .await?;
        tokio::fs::rename(output, input)
            .await
            .context("staging the renderer's material copy")
    }

    pub async fn draw(&self, recipe: Recipe, job: &Path, input: &Path) -> anyhow::Result<()> {
        match recipe {
            Recipe::Image => {
                self.image(job, input).await?;
            }
            Recipe::Vector => {
                let side = LARGE_SIDE.to_string();
                self.step(
                    job,
                    Reach::Job,
                    "rsvg-convert",
                    &[
                        "--keep-aspect-ratio".into(),
                        "--width".into(),
                        side.into(),
                        "--output".into(),
                        job.join(PAGE).into(),
                        input.into(),
                    ],
                    STEP_TIMEOUT,
                )
                .await?;
            }
            Recipe::Video => self.video(job, input).await?,
            Recipe::Audio => self.audio(job, input).await?,
            Recipe::Pdf => self.pdf(job, input).await?,
            Recipe::Office | Recipe::Text => self.office(job, input).await?,
            Recipe::Model => self.model(job, input).await?,
        }
        self.pictures(job).await
    }

    async fn image(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        // The first frame or layer. `[0]` is the program's own syntax, on a name this server chose.
        let mut first = input.as_os_str().to_owned();
        first.push("[0]");
        self.step(
            job,
            Reach::Job,
            "convert",
            &[
                first,
                "-auto-orient".into(),
                "-resize".into(),
                format!("{LARGE_SIDE}x{LARGE_SIDE}>").into(),
                job.join(PAGE).into(),
            ],
            STEP_TIMEOUT,
        )
        .await
    }

    async fn video(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        let scale = format!(
            "thumbnail=24,scale={LARGE_SIDE}:{LARGE_SIDE}:force_original_aspect_ratio=decrease"
        );
        let frame = |skip: &[&str]| -> Vec<OsString> {
            let mut args: Vec<OsString> = vec!["-nostdin".into(), "-v".into(), "error".into()];
            args.extend(skip.iter().map(OsString::from));
            args.extend([
                "-i".into(),
                input.into(),
                "-frames:v".into(),
                "1".into(),
                "-vf".into(),
                OsString::from(&scale),
                "-y".into(),
                job.join(PAGE).into(),
            ]);
            args
        };
        // A second in, past a fade from black; a clip shorter than that from its start.
        let skipped = self
            .step(
                job,
                Reach::Job,
                "ffmpeg",
                &frame(&["-ss", "1"]),
                STEP_TIMEOUT,
            )
            .await;
        if skipped.is_ok() && job.join(PAGE).exists() {
            return Ok(());
        }
        self.step(job, Reach::Job, "ffmpeg", &frame(&[]), STEP_TIMEOUT)
            .await
    }

    async fn audio(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        // Its cover, when it has one.
        let cover: Vec<OsString> = vec![
            "-nostdin".into(),
            "-v".into(),
            "error".into(),
            "-i".into(),
            input.into(),
            "-an".into(),
            "-frames:v".into(),
            "1".into(),
            "-vf".into(),
            format!("scale={LARGE_SIDE}:{LARGE_SIDE}:force_original_aspect_ratio=decrease").into(),
            "-y".into(),
            job.join(PAGE).into(),
        ];
        let covered = self
            .step(job, Reach::Job, "ffmpeg", &cover, STEP_TIMEOUT)
            .await;
        if covered.is_ok() && job.join(PAGE).exists() {
            return Ok(());
        }
        // Otherwise the shape of its first minutes.
        let wave: Vec<OsString> = vec![
            "-nostdin".into(),
            "-v".into(),
            "error".into(),
            "-t".into(),
            "300".into(),
            "-i".into(),
            input.into(),
            "-filter_complex".into(),
            "aformat=channel_layouts=mono,showwavespic=s=1280x640:colors=#6f8fd8".into(),
            "-frames:v".into(),
            "1".into(),
            "-y".into(),
            job.join(PAGE).into(),
        ];
        self.step(job, Reach::Job, "ffmpeg", &wave, STEP_TIMEOUT)
            .await
    }

    async fn pdf(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        self.step(
            job,
            Reach::Job,
            "pdftoppm",
            &[
                "-png".into(),
                "-singlefile".into(),
                "-f".into(),
                "1".into(),
                "-l".into(),
                "1".into(),
                "-scale-to".into(),
                LARGE_SIDE.to_string().into(),
                input.into(),
                job.join("page").into(),
            ],
            STEP_TIMEOUT,
        )
        .await
    }

    async fn office(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        let profile = format!("-env:UserInstallation=file://{}", job.join("lo").display());
        let out = job.join("pdf");
        let _turn = self
            .office
            .acquire()
            .await
            .context("waiting for LibreOffice")?;
        self.step(
            job,
            Reach::Tmp,
            "soffice",
            &[
                "--headless".into(),
                "--norestore".into(),
                profile.into(),
                "--convert-to".into(),
                // The first page only, however long the document is.
                r#"pdf:writer_pdf_Export:{"PageRange":{"type":"string","value":"1"}}"#.into(),
                "--outdir".into(),
                (&out).into(),
                input.into(),
            ],
            CONVERT_TIMEOUT,
        )
        .await?;
        let Some(stem) = input.file_stem() else {
            bail!("the job's input has no name");
        };
        let mut pdf = OsString::from(stem);
        pdf.push(".pdf");
        self.pdf(job, &out.join(pdf)).await
    }

    async fn model(&self, job: &Path, input: &Path) -> anyhow::Result<()> {
        let format = input.extension().and_then(|value| value.to_str());
        let verbosity = if format == Some("fbx") {
            "--verbose=error"
        } else {
            "--verbose=quiet"
        };
        let mut arguments = vec![
            "--no-config".into(),
            verbosity.into(),
            "--rendering-backend=egl".into(),
            format!("--resolution={LARGE_SIDE},{LARGE_SIDE}").into(),
            "--no-background".into(),
            "--camera-azimuth-angle=35".into(),
            "--camera-elevation-angle=25".into(),
            "--camera-zoom-factor=0.7".into(),
        ];
        if let Some(format @ ("ply" | "fbx")) = format {
            let mut header = Vec::new();
            tokio::fs::File::open(input)
                .await?
                .take(MODEL_HEADER_MAX)
                .read_to_end(&mut header)
                .await?;
            arguments.extend(model_header_options(format, &header));
        }
        let mut output = OsString::from("--output=");
        output.push(job.join(PAGE));
        arguments.extend([output, input.into()]);
        self.step(job, Reach::Gpu, "f3d", &arguments, STEP_TIMEOUT)
            .await
    }

    /// The page as both pictures.
    async fn pictures(&self, job: &Path) -> anyhow::Result<()> {
        let page = job.join(PAGE);
        anyhow::ensure!(page.exists(), "the recipe drew nothing");
        self.step(
            job,
            Reach::Job,
            "convert",
            &[
                page.into(),
                "-resize".into(),
                format!("{LARGE_SIDE}x{LARGE_SIDE}>").into(),
                "-strip".into(),
                "-quality".into(),
                QUALITY.into(),
                "-write".into(),
                job.join(LARGE).into(),
                "-resize".into(),
                format!("{SMALL_SIDE}x{SMALL_SIDE}>").into(),
                job.join(SMALL).into(),
            ],
            STEP_TIMEOUT,
        )
        .await
    }

    /// One step: `program` in its own process group, confined, with the job as its home and
    /// nothing of the server's environment. Whatever it left running goes with it.
    async fn step(
        &self,
        job: &Path,
        reach: Reach,
        program: &str,
        args: &[OsString],
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let mut command = std::process::Command::new(&self.program);
        command.arg("confine").arg(job);
        match reach {
            Reach::Job => {}
            Reach::Gpu => {
                command.arg("--gpu");
            }
            Reach::Tmp => {
                command.arg("--tmp");
            }
        }
        command
            .arg("--")
            .arg(program)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", job)
            .env("TMPDIR", job)
            .env("MAGICK_TMPDIR", job)
            .env("LANG", "C.UTF-8")
            .current_dir(job)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        if reach == Reach::Gpu {
            command
                .env("NVIDIA_VISIBLE_DEVICES", "all")
                .env("NVIDIA_DRIVER_CAPABILITIES", "all");
        }
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        let child = command
            .spawn()
            .with_context(|| format!("starting {program}"))?;
        let group = child.id().and_then(|id| Pid::from_raw(id.cast_signed()));
        let finished = tokio::time::timeout(timeout, child.wait_with_output()).await;
        if let Some(group) = group {
            // Already gone, as a rule, and then this has nothing to say.
            let _ = kill_process_group(group, Signal::KILL);
        }
        let finished = finished
            .map_err(|_| anyhow::anyhow!("{program} took longer than {timeout:?}"))?
            .with_context(|| format!("waiting for {program}"))?;
        if finished.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&finished.stderr);
        let start = stderr.len().saturating_sub(MAX_LOGGED_ERROR);
        let tail = stderr.get(start..).unwrap_or_default();
        bail!("{program} exited with {}: {}", finished.status, tail.trim());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recipe_follows_the_file() {
        for (name, recipe) in [
            ("a.docx", Recipe::Office),
            ("a.XLSX", Recipe::Office),
            ("a.pptx", Recipe::Office),
            ("index.html", Recipe::Office),
            ("a.pdf", Recipe::Pdf),
            ("a.md", Recipe::Text),
            ("main.rs", Recipe::Text),
            ("a.png", Recipe::Image),
            ("a.psd", Recipe::Image),
            ("a.svg", Recipe::Vector),
            ("a.mp4", Recipe::Video),
            ("a.flac", Recipe::Audio),
            ("a.glb", Recipe::Model),
            ("a.step", Recipe::Model),
        ] {
            assert_eq!(Recipe::of(name, None), Some(recipe), "{name}");
        }
        assert_eq!(Recipe::of("a.usdz", None), None);
        assert_eq!(Recipe::of("a.dwg", None), None);
        assert_eq!(Recipe::of("a.gltf", None), Some(Recipe::Model));
        assert_eq!(Recipe::of("a.bin", None), None);
        assert_eq!(Recipe::of("clip", Some("video/mp4")), Some(Recipe::Video));
        assert_eq!(
            Recipe::of("paper", Some("application/pdf")),
            Some(Recipe::Pdf)
        );
    }

    #[test]
    fn a_stage_goes_to_its_own_server() {
        assert!(is_stage("a/b.USDZ"));
        assert!(is_stage("b.usda"));
        assert!(!is_stage("b.glb"));
    }

    #[test]
    fn an_input_is_never_named_by_the_person() {
        let name = |recipe: Recipe, file: &str| recipe.input_name(file, None);
        assert_eq!(name(Recipe::Office, "my report.DOCX"), "input.docx");
        assert_eq!(name(Recipe::Text, "notes.md"), "input.txt");
        assert_eq!(name(Recipe::Image, "-write x.png"), "input.png");
        assert_eq!(name(Recipe::Image, "a.p/../ng"), "input");
        assert_eq!(name(Recipe::Image, "noextension"), "input");
        assert_eq!(
            Recipe::Pdf.input_name("paper", Some("application/pdf")),
            "input.pdf"
        );
    }

    #[test]
    fn only_timed_media_is_read_from_its_ends() {
        assert!(Recipe::Video.reads_from_ends());
        assert!(Recipe::Audio.reads_from_ends());
        assert!(!Recipe::Pdf.reads_from_ends());
        assert!(!Recipe::Model.reads_from_ends());
    }
    #[test]
    fn the_ply_header_selects_only_a_declared_color_array() {
        let colored = b"ply\r\nformat binary_little_endian 1.0\r\nelement vertex 3\r\nproperty float x\r\nproperty uchar red\r\nproperty uchar green\r\nproperty uchar blue\r\nend_header\r\n\xff";
        assert_eq!(
            model_header_options("ply", colored),
            [
                "--coloring-mode=direct",
                "--coloring-field=points",
                "--coloring-array=RGB"
            ]
        );
        let alpha = b"ply\nformat ascii 1.0\nelement face 1\nproperty list uchar int vertex_indices\nproperty uchar red\nproperty uchar green\nproperty uchar blue\nproperty uchar alpha\nend_header\n";
        assert_eq!(ply_colors(alpha), Some(("cells", "RGBA")));
        let none = b"ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nend_header\n";
        assert!(model_header_options("ply", none).is_empty());
    }

    #[test]
    fn only_identified_ascii_fbx_bypasses_the_binary_content_probe() {
        let ascii = b"; FBX 7.5.0 project file\nFBXHeaderExtension: {\nFBXVersion: 7500\n}\n";
        assert_eq!(
            model_header_options("fbx", ascii),
            ["--force-reader=FBX", "--skip-content-check"]
        );
        assert!(model_header_options("fbx", b"Kaydara FBX Binary  \0\x1a\0").is_empty());
        assert!(model_header_options("fbx", b"; FBX notes without a header").is_empty());
    }
}
