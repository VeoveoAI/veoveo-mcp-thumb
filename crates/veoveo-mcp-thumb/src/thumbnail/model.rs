//! A model's companion files and the authorization binding of its kept pictures.
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, ensure};
use futures::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};

use super::{Thumbnails, file_of, keep, key};
use crate::{
    contract::{BranchName, FilePath, RepositoryId, Thumbnail, ThumbnailSize},
    hub::{Probe, Reader},
    model_inputs::{InputKind, MAX_INPUTS, relative_to},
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
    key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contributors {
    files: BTreeMap<FilePath, String>,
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
        let key = key(&format!(
            "model-lore\0{repository}\0{revision}\0{root}\0{}",
            probe.address
        ));
        Ok(Self {
            reader,
            repository,
            branch,
            root,
            probe,
            key,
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

    async fn verify(&self, contributors: Contributors) -> bool {
        stream::iter(contributors.files)
            .map(|(path, expected)| async move {
                self.reader
                    .probe(self.repository, &self.branch, &path)
                    .await
                    .is_ok_and(|probe| probe.address == expected)
            })
            .buffer_unordered(VERIFY_AT_ONCE)
            .all(std::future::ready)
            .await
    }
}

impl Thumbnails {
    fn model_manifest(&self, source: &ModelSource<'_>) -> PathBuf {
        self.kept.join(format!("{}.contributors", source.key))
    }

    pub(super) async fn ready_model(
        &self,
        source: &ModelSource<'_>,
        size: ThumbnailSize,
    ) -> Option<Thumbnail> {
        let picture = self.kept_picture(&source.key, size).await?;
        let noted = tokio::fs::read(self.model_manifest(source)).await.ok()?;
        let contributors = serde_json::from_slice::<Contributors>(&noted).ok()?;
        source.verify(contributors).await.then_some(picture)
    }

    pub(super) async fn model_picture(
        &self,
        source: &ModelSource<'_>,
        size: ThumbnailSize,
    ) -> Thumbnail {
        if let Some(picture) = self.ready_model(source, size).await {
            return picture;
        }
        let turn = self.turn(&source.key);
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
        self.kept_picture(&source.key, size)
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
                queue.extend(
                    materials
                        .into_iter()
                        .map(|material| (path.clone(), material)),
                );
            }
        }
        self.renderer
            .draw(Recipe::Model, job.path(), &input)
            .await?;
        let manifest = self.model_manifest(source);
        let partial = manifest.with_extension("contributors-partial");
        tokio::fs::write(&partial, serde_json::to_vec(&Contributors { files })?).await?;
        for size in [ThumbnailSize::Small, ThumbnailSize::Large] {
            keep(
                &job.path().join(file_of(size)),
                &self.path(&source.key, size),
            )
            .await?;
        }
        tokio::fs::rename(partial, manifest).await?;
        Ok(())
    }
}
