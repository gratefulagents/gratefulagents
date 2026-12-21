//! Install a reviewed snapshot as an ordinary skill. A receipt belongs to
//! exactly one folder, so copying a project preserves its update source.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest;
use runner_core::skills::{self, DISABLED, Skill};
use rustix::fs::{Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize};

use super::{Files, MAX_BYTES, MAX_FILE, MAX_FILES, Preview, Source, hex};
use crate::Service;

const RECEIPT: &str = ".grateful-source.json";

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Receipt {
    id: String,
    tree: String,
    hash: String,
}

fn hash(files: &Files) -> String {
    hex(digest::digest(&digest::SHA256, &serde_json::to_vec(files).unwrap()).as_ref())
}

#[derive(Clone)]
pub struct Installed {
    pub skill: Skill,
    pub enabled: bool,
    pub source: Option<Source>,
    receipt: Option<Receipt>,
}

pub fn installed(dir: &Path) -> Vec<Installed> {
    skills::installed(dir)
        .into_iter()
        .map(|skill| {
            let receipt = read_receipt(&skill.path.with_file_name(RECEIPT)).ok();
            let source = receipt
                .as_ref()
                .and_then(|r| Source::parse(&r.id).ok())
                .filter(|s| s.name() == skill.name);
            Installed {
                enabled: skill.enabled(),
                skill,
                source,
                receipt,
            }
        })
        .collect()
}

fn read_receipt(path: &Path) -> Result<Receipt> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 1024,
        "Invalid skill source."
    );
    Ok(serde_json::from_reader(File::open(path)?)?)
}

impl Installed {
    /// No local files should disappear when an update is accepted, even if
    /// they were added after the user opened the preview.
    pub fn unchanged_files(&self) -> Result<Files> {
        let folder = self.skill.path.parent().context("No skill folder.")?;
        let receipt = read_receipt(&folder.join(RECEIPT))?;
        let files = files(folder)?;
        ensure!(
            Some(&receipt) == self.receipt.as_ref()
                && receipt.hash == hash(&files)
                && self.enabled == self.skill.enabled(),
            "{} has local changes. Save those changes elsewhere and restore the original files before updating or removing it.",
            self.skill.name
        );
        Ok(files)
    }
}

/// A complete text snapshot or an error, never a truncated cloud skill.
pub fn files(folder: &Path) -> Result<Files> {
    ensure!(
        folder.symlink_metadata()?.is_dir(),
        "The skill folder cannot be a link."
    );
    let mut found = Files::new();
    let mut folders = vec![folder.to_owned()];
    let mut remaining = MAX_BYTES;
    let mut dirs = 0;
    while let Some(dir) = folders.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            let relative = path.strip_prefix(folder)?;
            let name = relative
                .to_str()
                .context("A skill file name is not UTF-8.")?;
            if kind.is_dir() {
                dirs += 1;
                ensure!(
                    dirs <= MAX_FILES * 16 && relative.components().count() <= 16,
                    "Too many skill folders."
                );
                folders.push(path);
                continue;
            }
            ensure!(
                kind.is_file(),
                "A skill file is a link or special file: {name}"
            );
            if matches!(name, RECEIPT | DISABLED) {
                continue;
            }
            ensure!(
                found.len() < MAX_FILES,
                "A skill can have at most {MAX_FILES} files."
            );
            let mut text = String::new();
            let limit = MAX_FILE.min(remaining);
            File::open(&path)?
                .take(limit as u64 + 1)
                .read_to_string(&mut text)
                .with_context(|| format!("Could not read {name} as text."))?;
            ensure!(
                text.len() <= limit,
                "This skill exceeds 2 MB or {name} exceeds 512 KB."
            );
            remaining -= text.len();
            found.insert(name.to_owned(), text);
        }
    }
    ensure!(found.contains_key("SKILL.md"), "The skill has no SKILL.md.");
    Ok(found)
}

/// Pin each destination directory. A repository can contain a symlink in
/// place of `.agents`, `skills` or the skill itself.
fn child(dir: &File, name: &str, create: bool) -> Result<File> {
    if create
        && let Err(err) = mkdirat(dir, name, Mode::RWXU)
        && err != rustix::io::Errno::EXIST
    {
        return Err(err.into());
    }
    Ok(openat(
        dir,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("Could not open {name} as a folder. Links are not supported."))?
    .into())
}

impl Service {
    fn destination(&self, project: Option<&Path>, create: bool) -> Result<File> {
        let dir = match project {
            Some(root) => child(&File::open(root)?, ".agents", create)?,
            None => File::open(&self.0.home)?,
        };
        child(&dir, "skills", create)
    }

    fn check_target(&self, project: Option<&Path>, skill: &Installed) -> Result<()> {
        skills::check_name(&skill.skill.name)?;
        let dir = project
            .map(skills::project_dir)
            .unwrap_or_else(|| self.skills_dir());
        ensure!(
            skill.skill.path == dir.join(&skill.skill.name).join("SKILL.md"),
            "The skill's location changed."
        );
        Ok(())
    }

    pub fn switch_skill(&self, project: Option<&Path>, skill: &Installed, on: bool) -> Result<()> {
        self.check_target(project, skill)?;
        let dir = child(&self.destination(project, false)?, &skill.skill.name, false)?;
        if on {
            unlinkat(&dir, DISABLED, rustix::fs::AtFlags::empty())?;
        } else {
            openat(
                &dir,
                DISABLED,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
        }
        Ok(())
    }

    pub fn install_skill(
        &self,
        project: Option<&Path>,
        preview: &Preview,
        update: Option<&Installed>,
    ) -> Result<()> {
        let name = preview.source.name();
        let dest = self.destination(project, update.is_none())?;
        let root = project.unwrap_or(&self.0.home);
        let stage = tempfile::Builder::new()
            .prefix(".grateful-skill-")
            .tempdir_in(root)?;
        for (path, text) in &preview.files {
            let target = stage.path().join(path);
            fs::create_dir_all(target.parent().unwrap())?;
            File::create_new(target)?.write_all(text.as_bytes())?;
        }
        let receipt = Receipt {
            id: preview.source.0.clone(),
            tree: preview.tree.clone(),
            hash: hash(&preview.files),
        };
        serde_json::to_writer(File::create_new(stage.path().join(RECEIPT))?, &receipt)?;
        let flags = if let Some(old) = update {
            self.check_target(project, old)?;
            ensure!(
                old.source.as_ref() == Some(&preview.source),
                "The source of this skill changed."
            );
            if !old.enabled {
                File::create_new(stage.path().join(DISABLED))?;
            }
            old.unchanged_files()?;
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        // Exchange leaves the old version in the temporary folder until the
        // new one is in place. A failed rename leaves the original intact.
        publish(stage.path(), &dest, name, flags)
    }

    pub fn remove_download(&self, project: &Path, old: &Installed) -> Result<()> {
        self.check_target(Some(project), old)?;
        let dir = self.destination(Some(project), false)?;
        let temp = tempfile::tempdir_in(project)?;
        old.unchanged_files()?;
        renameat_with(
            &dir,
            &old.skill.name,
            rustix::fs::CWD,
            temp.path().join("removed"),
            RenameFlags::NOREPLACE,
        )?;
        temp.close()?;
        Ok(())
    }
}

fn publish(stage: &Path, dest: &File, name: &str, flags: RenameFlags) -> Result<()> {
    if let Err(err) = renameat_with(rustix::fs::CWD, stage, dest, name, flags) {
        if std::io::Error::from(err).kind() == ErrorKind::AlreadyExists {
            bail!("A folder named {name} already exists. Nothing was replaced.");
        }
        return Err(err.into());
    }
    Ok(())
}
