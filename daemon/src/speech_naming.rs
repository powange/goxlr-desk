//! Recordings named after what's said in them. The speech recognition engine is whisper.cpp's
//! command line program with its multilingual 'base' model: both are downloaded (and checked
//! against the SHA-256 below) when the option is turned on, then each new recording is
//! transcribed, and renamed when something was understood.

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc::Sender;

/// The whisper.cpp build used (its GitHub release)
const ENGINE_BUILD: &str = "b5907";

const MODEL_NAME: &str = "ggml-base.bin";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin";
const MODEL_SHA256: &str = "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe";
const MODEL_SIZE: u64 = 147_951_465;

/// The longest name made from a transcript (characters, before the extension)
const MAX_NAME_LENGTH: usize = 60;

enum ArchiveKind {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Zip,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    TarGz,
}

struct EngineAsset {
    file: &'static str,
    sha256: &'static str,
    size: u64,
    kind: ArchiveKind,
    /// The program, inside the archive
    program: &'static str,
}

fn engine_asset() -> Option<EngineAsset> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return Some(EngineAsset {
        file: "whisper-bin-x64.zip",
        sha256: "ecca07b277d943e9b9f4712856a144b857271a6b333104e511e1988e80db582b",
        size: 9_168_428,
        kind: ArchiveKind::Zip,
        program: "Release/whisper-cli.exe",
    });
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    return Some(EngineAsset {
        file: "whisper-bin-win-cpu-arm64.zip",
        sha256: "4e522946827dcbc517d3cd7ee8d6cfe760e8143076924ac8513622694aa3ccfd",
        size: 4_379_517,
        kind: ArchiveKind::Zip,
        program: "Release/whisper-cli.exe",
    });
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Some(EngineAsset {
        file: "whisper-bin-ubuntu-x64.tar.gz",
        sha256: "a6199027fe5b4239c84171d2bca4c0ff44ec86a515494d5a39b237b212d429bd",
        size: 10_413_708,
        kind: ArchiveKind::TarGz,
        program: "whisper-bin-ubuntu-x64/whisper-cli",
    });
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return Some(EngineAsset {
        file: "whisper-bin-ubuntu-arm64.tar.gz",
        sha256: "da2e86ac058e1db0281167355428665b82c0d92e4506d186a3894bec55ceefef",
        size: 4_623_550,
        kind: ArchiveKind::TarGz,
        program: "whisper-bin-ubuntu-arm64/whisper-cli",
    });
    #[allow(unreachable_code)]
    None
}

/// Whether the engine exists for this platform
pub fn supported() -> bool {
    engine_asset().is_some()
}

fn engine_dir(dir: &Path) -> PathBuf {
    dir.join(format!("engine-{ENGINE_BUILD}"))
}

fn program_path(dir: &Path) -> Option<PathBuf> {
    engine_asset().map(|asset| engine_dir(dir).join(asset.program))
}

fn model_path(dir: &Path) -> PathBuf {
    dir.join(MODEL_NAME)
}

pub fn is_installed(dir: &Path) -> bool {
    program_path(dir).is_some_and(|program| program.is_file()) && model_path(dir).is_file()
}

/// What the download reports to the worker
pub enum SpeechMessage {
    Progress(u8),
    Ready,
    Failed(String),
}

/// Downloads what's missing (engine, model), reporting the progress
pub async fn install(dir: PathBuf, sender: Sender<SpeechMessage>) {
    let message = match download_all(&dir, &sender).await {
        Ok(()) => {
            info!("Speech recognition engine ready in {}", dir.display());
            SpeechMessage::Ready
        }
        Err(e) => {
            warn!("Unable to install the speech recognition engine: {e:#}");
            SpeechMessage::Failed(format!("{e:#}"))
        }
    };
    let _ = sender.send(message).await;
}

async fn download_all(dir: &Path, sender: &Sender<SpeechMessage>) -> Result<()> {
    let asset = engine_asset().ok_or_else(|| anyhow!("Speech recognition isn't available here"))?;
    std::fs::create_dir_all(dir)?;
    let client = reqwest::ClientBuilder::new()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .build()?;

    let total = asset.size + MODEL_SIZE;
    let mut done = 0;

    if !program_path(dir).is_some_and(|program| program.is_file()) {
        let url = format!(
            "https://github.com/ggml-org/whisper.cpp/releases/download/{ENGINE_BUILD}/{}",
            asset.file
        );
        let archive = dir.join(format!("{}.partial", asset.file));
        download(&client, &url, &archive, asset.sha256, sender, done, total).await?;
        let target = engine_dir(dir);
        let staging = dir.join(format!("engine-{ENGINE_BUILD}.partial"));
        let _ = std::fs::remove_dir_all(&staging);
        let extracted = tokio::task::spawn_blocking({
            let (archive, staging) = (archive.clone(), staging.clone());
            move || extract(&asset.kind, &archive, &staging)
        })
        .await?;
        let _ = std::fs::remove_file(&archive);
        extracted?;
        let _ = std::fs::remove_dir_all(&target);
        std::fs::rename(&staging, &target)?;
        remove_old_engines(dir);
    }
    done += asset.size;

    if !model_path(dir).is_file() {
        let partial = dir.join(format!("{MODEL_NAME}.partial"));
        download(
            &client,
            MODEL_URL,
            &partial,
            MODEL_SHA256,
            sender,
            done,
            total,
        )
        .await?;
        std::fs::rename(&partial, model_path(dir))?;
    }
    Ok(())
}

/// Downloads to `path`, checks its SHA-256 (removed when it doesn't match)
async fn download(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
    sha256: &str,
    sender: &Sender<SpeechMessage>,
    before: u64,
    total: u64,
) -> Result<()> {
    use futures_util::StreamExt;
    use std::io::Write;

    debug!("Downloading {url}");
    let response = client.get(url).send().await?.error_for_status()?;
    let mut file = std::fs::File::create(path)?;
    let mut stream = response.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_percent = u8::MAX;
    while let Some(bytes) = stream.next().await {
        let bytes = bytes?;
        file.write_all(&bytes)?;
        downloaded += bytes.len() as u64;
        let percent = (((before + downloaded).min(total) * 100) / total.max(1)) as u8;
        if percent != last_percent {
            last_percent = percent;
            let _ = sender.send(SpeechMessage::Progress(percent)).await;
        }
    }
    file.flush()?;
    drop(file);

    let actual = crate::firmware::firmware_update::sha256_of(path)?;
    if actual != sha256 {
        let _ = std::fs::remove_file(path);
        bail!("The download of {url} is damaged (SHA-256 {actual})");
    }
    Ok(())
}

fn extract(kind: &ArchiveKind, archive: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    match kind {
        ArchiveKind::Zip => {
            let file = std::fs::File::open(archive)?;
            zip::ZipArchive::new(file)?.extract(target)?;
        }
        ArchiveKind::TarGz => {
            #[cfg(target_os = "linux")]
            {
                let file = std::fs::File::open(archive)?;
                tar::Archive::new(flate2::read::GzDecoder::new(file)).unpack(target)?;
            }
            #[cfg(not(target_os = "linux"))]
            bail!("Unsupported archive");
        }
    }
    Ok(())
}

/// Engines of other builds, left by an earlier version
fn remove_old_engines(dir: &Path) {
    let current = format!("engine-{ENGINE_BUILD}");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("engine-") && name != current {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// What's said in a recording, None when nothing was understood
pub fn transcribe(dir: &Path, audio: &Path, language: Option<&str>) -> Result<Option<String>> {
    let program =
        program_path(dir).ok_or_else(|| anyhow!("Speech recognition isn't available here"))?;
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2);

    let mut command = std::process::Command::new(&program);
    command
        .arg("-m")
        .arg(model_path(dir))
        .arg("-f")
        .arg(audio)
        .args(["-l", language.unwrap_or("auto")])
        // Text only: no timestamps, no progress
        .args(["-nt", "-np"])
        .args(["-t", &threads.to_string()]);
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // No console window
        command.creation_flags(0x0800_0000);
    }

    let output = command
        .output()
        .with_context(|| format!("Unable to run {}", program.display()))?;
    if !output.status.success() {
        bail!(
            "Speech recognition failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = clean_transcript(&String::from_utf8_lossy(&output.stdout));
    Ok((!text.is_empty()).then_some(text))
}

/// Whisper marks what isn't speech between brackets: '[BLANK_AUDIO]', '(music)', '*laughs*'
fn clean_transcript(raw: &str) -> String {
    let mut text = String::new();
    let mut depth = 0i32;
    for c in raw.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => text.push(c),
            _ => {}
        }
    }
    let text: String = text
        .split('*')
        .enumerate()
        .filter(|(index, _)| index % 2 == 0)
        .map(|(_, part)| part)
        .collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A file name (without extension) from what was said, valid on Windows, Linux and macOS.
/// None when nothing usable is left.
pub fn name_from_transcript(text: &str) -> Option<String> {
    let mut name = String::new();
    for c in text.chars() {
        let c = match c {
            '’' | '‘' | '`' => '\'',
            c => c,
        };
        if c.is_alphanumeric() || matches!(c, '\'' | '-' | '_' | ',' | '!' | '&' | '+') {
            name.push(c);
        } else {
            // Separators, and what files can't have: \ / : * ? " < > | and control characters
            name.push(' ');
        }
    }
    let mut name = name.split_whitespace().collect::<Vec<_>>().join(" ");

    // Not too long: whole words, up to the limit
    if name.chars().count() > MAX_NAME_LENGTH {
        let mut short = String::new();
        for word in name.split(' ') {
            let length =
                short.chars().count() + word.chars().count() + usize::from(!short.is_empty());
            if length > MAX_NAME_LENGTH {
                break;
            }
            if !short.is_empty() {
                short.push(' ');
            }
            short.push_str(word);
        }
        if short.is_empty() {
            short = name.chars().take(MAX_NAME_LENGTH).collect();
        }
        name = short;
    }

    // Windows refuses names ending with a dot or a space, and its device names
    let name = name.trim_end_matches(['.', ' ']).trim().to_string();
    if !name.chars().any(char::is_alphanumeric) {
        return None;
    }
    const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let upper = name.to_uppercase();
    let reserved = RESERVED.contains(&upper.as_str())
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.chars().nth(3).is_some_and(|c| c.is_ascii_digit()));
    Some(if reserved { format!("{name}_") } else { name })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcripts() {
        assert_eq!(clean_transcript(" [BLANK_AUDIO]\n"), "");
        assert_eq!(clean_transcript(" (music) Hello there!\n"), "Hello there!");
        assert_eq!(
            clean_transcript(" *laughs* Bienvenue\n sur le stream\n"),
            "Bienvenue sur le stream"
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            name_from_transcript("Bienvenue sur le stream !").as_deref(),
            Some("Bienvenue sur le stream !")
        );
        assert_eq!(
            name_from_transcript("What? Yes: \"no\" / maybe.").as_deref(),
            Some("What Yes no maybe")
        );
        assert_eq!(
            name_from_transcript("C’est l’heure...").as_deref(),
            Some("C'est l'heure")
        );
        assert_eq!(name_from_transcript("...?!"), None);
        assert_eq!(name_from_transcript("   "), None);
        assert_eq!(name_from_transcript("con").as_deref(), Some("con_"));
        assert_eq!(name_from_transcript("COM3").as_deref(), Some("COM3_"));
        assert_eq!(name_from_transcript("Combo").as_deref(), Some("Combo"));
        let long =
            "un deux trois quatre cinq six sept huit neuf dix onze douze treize quatorze quinze";
        let name = name_from_transcript(long).unwrap();
        assert!(name.chars().count() <= MAX_NAME_LENGTH);
        assert!(long.starts_with(&name));
        assert!(!name.ends_with(' '));
    }
}
