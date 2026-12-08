//! Finds the relative inputs of a model inside Thumb's confined job.
#[cfg(target_os = "linux")]
use std::io::Read as _;
#[cfg(any(target_os = "linux", test))]
use std::{collections::BTreeSet, path::Path};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::contract::FilePath;

pub(crate) const SCANNER: &str = "scan-model-inputs";
#[cfg(target_os = "linux")]
const MAX_TEXT: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_INPUTS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum InputKind {
    Asset,
    Material,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Input {
    pub(crate) kind: InputKind,
    pub(crate) path: String,
}

pub(crate) fn has_companions(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.eq_ignore_ascii_case("gltf") || extension.eq_ignore_ascii_case("obj")
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn run(args: &[String]) -> Result<()> {
    let [input, output] = args else {
        bail!("the model scanner requires an input and output")
    };
    let mut text = String::new();
    std::fs::File::open(input)?
        .take(MAX_TEXT + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_TEXT,
        "the model exceeds the metadata limit"
    );
    let inputs = parse_model(Path::new(input), &text)?;
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    serde_json::to_writer(output, &inputs).context("writing the model input list")
}

#[cfg(any(target_os = "linux", test))]
fn parse_model(input: &Path, text: &str) -> Result<BTreeSet<Input>> {
    let extension = input
        .extension()
        .and_then(|part| part.to_str())
        .unwrap_or_default();
    let result = match extension.to_ascii_lowercase().as_str() {
        "gltf" => gltf(text)?,
        "obj" => wavefront(text, InputKind::Material)?,
        "mtl" => wavefront(text, InputKind::Asset)?,
        _ => bail!("the model scanner does not read this format"),
    };
    ensure!(
        result.len() <= MAX_INPUTS,
        "the model has too many companion files"
    );
    Ok(result)
}

#[cfg(any(target_os = "linux", test))]
fn gltf(text: &str) -> Result<BTreeSet<Input>> {
    #[derive(Deserialize)]
    struct Model {
        #[serde(default)]
        buffers: Vec<Resource>,
        #[serde(default)]
        images: Vec<Resource>,
    }
    #[derive(Deserialize)]
    struct Resource {
        uri: Option<String>,
    }
    let model: Model = serde_json::from_str(text).context("reading glTF resource paths")?;
    model
        .buffers
        .into_iter()
        .chain(model.images)
        .filter_map(|resource| resource.uri)
        .filter(|uri| !uri.starts_with("data:"))
        .map(|uri| {
            ensure!(!uri.contains(['?', '#']), "glTF requires a local file path");
            Ok(Input {
                kind: InputKind::Asset,
                path: decoded_path(&uri)?,
            })
        })
        .collect()
}

#[cfg(any(target_os = "linux", test))]
fn decoded_path(uri: &str) -> Result<String> {
    let mut bytes = Vec::new();
    let mut input = uri.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = input
                .next()
                .and_then(|byte| char::from(byte).to_digit(16))
                .context("invalid glTF path escape")?;
            let low = input
                .next()
                .and_then(|byte| char::from(byte).to_digit(16))
                .context("invalid glTF path escape")?;
            bytes.push((high as u8) * 16 + low as u8);
        } else {
            bytes.push(byte);
        }
    }
    Ok(String::from_utf8(bytes)?)
}

#[cfg(any(target_os = "linux", test))]
fn wavefront(text: &str, kind: InputKind) -> Result<BTreeSet<Input>> {
    let mut inputs = BTreeSet::new();
    for line in text.lines() {
        let text = line.split('#').next().unwrap_or_default().trim();
        let Some((command, rest)) = text.split_once(char::is_whitespace) else {
            continue;
        };
        if kind == InputKind::Material && command == "mtllib" {
            for path in tokens(rest)? {
                inputs.insert(Input { kind, path });
            }
        } else if kind == InputKind::Asset {
            let command = command.to_ascii_lowercase();
            if command.starts_with("map_")
                || matches!(
                    command.as_str(),
                    "bump" | "decal" | "disp" | "norm" | "refl"
                )
            {
                inputs.insert(Input {
                    kind,
                    path: texture_path(&tokens(rest)?)?,
                });
            }
        }
        ensure!(
            inputs.len() <= MAX_INPUTS,
            "the model has too many companion files"
        );
    }
    Ok(inputs)
}

#[cfg(any(target_os = "linux", test))]
fn tokens(input: &str) -> Result<Vec<String>> {
    let mut items = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    for character in input.chars() {
        match character {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !token.is_empty() {
                    items.push(std::mem::take(&mut token));
                }
            }
            literal => token.push(literal),
        }
    }
    ensure!(!quoted, "unterminated quoted model path");
    if !token.is_empty() {
        items.push(token);
    }
    Ok(items)
}

#[cfg(any(target_os = "linux", test))]
fn texture_path(args: &[String]) -> Result<String> {
    let mut args = args;
    while let Some(option) = args.first().filter(|part| part.starts_with('-')) {
        args = &args[1..];
        let count = match option.as_str() {
            "-o" | "-s" | "-t" => {
                let count = args
                    .iter()
                    .take(3)
                    .take_while(|part| part.parse::<f32>().is_ok())
                    .count();
                ensure!(count > 0, "a texture option has no value");
                count
            }
            "-mm" => 2,
            "-blendu" | "-blendv" | "-boost" | "-texres" | "-clamp" | "-bm" | "-imfchan"
            | "-type" | "-colorspace" | "-cc" => 1,
            _ => bail!("an unknown texture option precedes the model path"),
        };
        args = args
            .get(count..)
            .context("a texture option is missing its values")?;
    }
    ensure!(!args.is_empty(), "there is no texture path");
    Ok(args.join(" "))
}

/// Resolve a reference within the repository before building a Lore request or a local filename.
pub(crate) fn relative_to(source: &FilePath, name: &str) -> Result<FilePath> {
    ensure!(
        !name.is_empty() && !name.starts_with('/') && !name.contains(['\\', ':']),
        "the model input is not a relative file"
    );
    let mut path: Vec<_> = source.segments().collect();
    path.pop();
    for segment in name.split('/') {
        match segment {
            "." => {}
            ".." => {
                path.pop()
                    .context("the model input escapes its repository")?;
            }
            "" => bail!("the model input contains an empty path segment"),
            segment => path.push(segment),
        }
    }
    Ok(FilePath::parse(path.join("/"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gltf_keeps_embedded_resources_and_finds_relative_buffers_and_textures() {
        let result = gltf(r#"{"buffers":[{"uri":"mesh.bin"}],"images":[{"uri":"../textures/base%20color.png"},{"uri":"data:image/png;base64,AA=="}]}"#).unwrap();
        assert_eq!(
            result
                .into_iter()
                .map(|input| input.path)
                .collect::<Vec<_>>(),
            ["../textures/base color.png", "mesh.bin"]
        );
    }

    #[test]
    fn obj_and_mtl_paths_are_relative_to_their_own_sources() {
        let obj = FilePath::parse("model/mesh.obj").unwrap();
        let materials = wavefront("mtllib assets/surface.mtl", InputKind::Material).unwrap();
        let mtl = relative_to(&obj, &materials.first().unwrap().path).unwrap();
        let textures = wavefront(
            "map_Kd -s 1 2 1 ../textures/base color.png",
            InputKind::Asset,
        )
        .unwrap();
        assert_eq!(
            relative_to(&mtl, &textures.first().unwrap().path)
                .unwrap()
                .as_str(),
            "model/textures/base color.png"
        );
        for refused in [
            "../../../secret.png",
            "https://external.example/asset",
            "/etc/passwd",
            "C:\\settings",
        ] {
            assert!(relative_to(&mtl, refused).is_err(), "{refused}");
        }
    }
}
