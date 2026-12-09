//! A model's companion files and the authorization binding of its kept pictures.
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, ensure};
use futures::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};

use super::{Thumbnails, file_of, keep, key};
use crate::{
    contract::{BranchName, FilePath, RepositoryId, Thumbnail, ThumbnailSize},
    hub::{Probe, Reader},
    model_inputs::{InputKind, MAX_INPUTS, from_object, relative_to},
    render::Recipe,
};

const MAX_MODEL_BYTES: u64 = 256 * 1024 * 1024;
const VERIFY_AT_ONCE: usize = 8;

pub(super) struct ModelSource<'a> {
    reader: &'a Reader,
    repository: &'a RepositoryId,
    branch: BranchName,
    root: &'a FilePath,
    probe: &'a Probe,
    source_key: String,
    picture_key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contributors {
    picture: String,
    files: BTreeMap<FilePath, String>,
}

impl Contributors {
    async fn verify<F, Fut>(&self, verified: F) -> bool
    where
        F: FnMut((FilePath, String)) -> Fut,
        Fut: Future<Output = bool>,
    {
        stream::iter(self.files.clone())
            .map(verified)
            .buffer_unordered(VERIFY_AT_ONCE)
            .all(std::future::ready)
            .await
    }
}

fn identities(
    repository: &RepositoryId,
    root: &FilePath,
    address: &str,
    revision: &str,
) -> (String, String) {
    let recipe = if root.file_name().to_ascii_lowercase().ends_with(".obj") {
        "model-lore-obj-texture"
    } else {
        "model-lore"
    };
    let source = key(&format!("{recipe}\0{repository}\0{root}\0{address}"));
    let picture = key(&format!("model-composition\0{source}\0{revision}"));
    (source, picture)
}

impl<'a> ModelSource<'a> {
    /// An authorized exact-revision read fixes the source location and root content.
    pub(super) fn new(
        reader: &'a Reader,
        repository: &'a RepositoryId,
        root: &'a FilePath,
        probe: &'a Probe,
    ) -> anyhow::Result<Self> {
        let revision = probe
            .revision
            .as_deref()
            .filter(|revision| {
                revision.len() == 64
                    && revision
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
            .context("the model's read omitted its exact revision")?;
        ensure!(
            !probe.address.is_empty(),
            "the model's read omitted its content address"
        );
        let branch = BranchName::parse(format!("@{revision}"))?;
        let (source_key, picture_key) = identities(repository, root, &probe.address, revision);
        Ok(Self {
            reader,
            repository,
            branch,
            root,
            probe,
            source_key,
            picture_key,
        })
    }

    async fn save(&self, path: &FilePath, size: &mut u64, to: &Path) -> anyhow::Result<String> {
        let probe = if path == self.root {
            self.probe.clone()
        } else {
            self.reader
                .probe(self.repository, &self.branch, path)
                .await?
        };
        ensure!(
            !probe.address.is_empty(),
            "a model contributor omitted its content address"
        );
        *size = size
            .checked_sub(probe.size)
            .context("the model and its companion files are too large")?;
        tokio::fs::create_dir_all(to.parent().context("a model input's directory")?).await?;
        self.reader
            .save_verified(self.repository, &self.branch, path, &probe, to)
            .await?;
        Ok(probe.address)
    }
}

impl Thumbnails {
    fn model_manifest(&self, source: &ModelSource<'_>) -> PathBuf {
        self.kept
            .join(format!("{}.contributors", source.source_key))
    }

    pub(super) async fn ready_model(
        &self,
        source: &ModelSource<'_>,
        size: ThumbnailSize,
    ) -> Option<Thumbnail> {
        let noted = tokio::fs::read(self.model_manifest(source)).await.ok()?;
        let contributors = serde_json::from_slice::<Contributors>(&noted).ok()?;
        if contributors.picture.len() != 64
            || !contributors
                .picture
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let verified = contributors
            .verify(|(path, expected)| async move {
                source
                    .reader
                    .probe(source.repository, &source.branch, &path)
                    .await
                    .is_ok_and(|probe| probe.address == expected)
            })
            .await;
        if !verified {
            return None;
        }
        self.kept_picture(&contributors.picture, size).await
    }

    pub(super) async fn model_picture(
        &self,
        source: &ModelSource<'_>,
        size: ThumbnailSize,
    ) -> Thumbnail {
        if let Some(picture) = self.ready_model(source, size).await {
            return picture;
        }
        let turn = self.turn(&source.source_key);
        let _turn = turn.lock().await;
        if let Some(picture) = self.ready_model(source, size).await {
            return picture;
        }
        let Ok(_permit) = self.permits.acquire().await else {
            return Thumbnail::default();
        };
        if let Err(error) = self.draw_model(source).await {
            tracing::warn!(error = %format!("{error:#}"), "the model and its companion files could not be drawn");
            return Thumbnail::default();
        }
        self.kept_picture(&source.picture_key, size)
            .await
            .unwrap_or_default()
    }

    async fn draw_model(&self, source: &ModelSource<'_>) -> anyhow::Result<()> {
        let job = tempfile::Builder::new()
            .prefix("job")
            .tempdir_in(&self.work)?;
        let root = job.path().join("source");
        let model = root.join(source.root.as_str());
        let input = model.with_file_name(Recipe::Model.input_name(source.root.file_name(), None));
        let mut bytes_left = MAX_MODEL_BYTES;
        source.save(source.root, &mut bytes_left, &input).await?;
        let mut queue: VecDeque<_> = self
            .renderer
            .inputs(job.path(), &input, 0)
            .await?
            .into_iter()
            .map(|input| (source.root.clone(), input))
            .collect();
        let mut files = BTreeMap::new();
        let mut materials_to_rebase = Vec::new();
        while let Some((from, next)) = queue.pop_front() {
            let path = relative_to(&from, &next.path)?;
            ensure!(
                path != *source.root,
                "a model companion names the root itself"
            );
            if files.contains_key(&path) {
                continue;
            }
            ensure!(
                files.len() < MAX_INPUTS,
                "the model has too many companion files"
            );
            let local = root.join(path.as_str());
            ensure!(
                local != input,
                "a companion conflicts with the job's input filename"
            );
            let address = source.save(&path, &mut bytes_left, &local).await?;
            files.insert(path.clone(), address);
            if next.kind == InputKind::Material {
                let materials = self
                    .renderer
                    .inputs(job.path(), &local, files.len())
                    .await?;
                let mut replacements = BTreeMap::new();
                for material in materials {
                    let target = relative_to(&path, &material.path)?;
                    let rebased = from_object(source.root, &target);
                    if rebased != material.path {
                        replacements.insert(material.path.clone(), rebased);
                    }
                    queue.push_back((path.clone(), material));
                }
                if !replacements.is_empty() {
                    materials_to_rebase.push((local, replacements));
                }
            }
        }
        for (index, (material, replacements)) in materials_to_rebase.iter().enumerate() {
            self.renderer
                .rebase_material(job.path(), material, replacements, index)
                .await?;
        }
        self.renderer
            .draw(Recipe::Model, job.path(), &input)
            .await?;
        let manifest = self.model_manifest(source);
        for size in [ThumbnailSize::Small, ThumbnailSize::Large] {
            keep(
                &job.path().join(file_of(size)),
                &self.path(&source.picture_key, size),
            )
            .await?;
        }
        let picture = source.picture_key.clone();
        let directory = self.kept.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            serde_json::to_writer(file.as_file_mut(), &Contributors { picture, files })?;
            file.persist(manifest)?;
            Ok(())
        })
        .await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unchanged_contributors_allow_cross_revision_reuse() {
        let repository = RepositoryId::parse("robot").unwrap();
        let root = FilePath::parse("scene/body.gltf").unwrap();
        let sibling = FilePath::parse("other/body.gltf").unwrap();
        let (source, first) = identities(&repository, &root, "root", "first");
        let (later_source, later) = identities(&repository, &root, "root", "later");
        assert_eq!(source, later_source);
        assert_ne!(first, later);
        assert_ne!(source, identities(&repository, &sibling, "root", "first").0);
        let buffer = FilePath::parse("scene/mesh.bin").unwrap();
        let contributor = Contributors {
            picture: first,
            files: BTreeMap::from([(buffer.clone(), "mesh-content".into())]),
        };
        for (actual, reusable) in [
            (Some("mesh-content"), true),
            (Some("changed"), false),
            (None, false),
        ] {
            assert_eq!(
                contributor
                    .verify(|(path, address)| std::future::ready(
                        path == buffer && actual == Some(address.as_str())
                    ))
                    .await,
                reusable
            );
        }
    }
}
