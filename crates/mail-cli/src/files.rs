use anyhow::{bail, ensure, Context, Result};
use cap_std::{ambient_authority, fs::Dir};
use regex::bytes::Regex;
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

pub struct Files {
    dir: Dir,
    base: PathBuf,
}
impl Files {
    pub fn confined(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let base = root.canonicalize()?;
        Ok(Self {
            dir: Dir::open_ambient_dir(&base, ambient_authority())?,
            base,
        })
    }
    fn relative(&self, path: &Path) -> Result<PathBuf> {
        let outside = || anyhow::anyhow!("files must be inside {}", self.base.display());
        let path = if path.is_absolute() {
            path.strip_prefix(&self.base).map_err(|_| outside())?
        } else {
            path
        };
        let mut rel = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => rel.push(name),
                Component::CurDir => continue,
                Component::ParentDir => {
                    if !rel.pop() {
                        return Err(outside());
                    }
                    continue;
                }
                _ => return Err(outside()),
            }
            if self
                .dir
                .symlink_metadata(&rel)
                .is_ok_and(|m| m.is_symlink())
            {
                let dest = self.base.join(&rel).canonicalize().map_err(|_| outside())?;
                rel = dest.strip_prefix(&self.base).map_err(|_| outside())?.into();
            }
        }
        Ok(rel)
    }
    pub fn check(&self, path: &Path) -> Result<()> {
        self.relative(path).map(|_| ())
    }
}
pub fn read_attachment(path: &Path, files: Option<&Files>) -> Result<Vec<u8>> {
    let f = match files {
        Some(m) => m.dir.open(m.relative(path)?)?.into_std(),
        None => fs::File::open(path)?,
    };
    ensure!(f.metadata()?.is_file(), "attachment must be a regular file");
    const MAX: usize = 25 * 1024 * 1024 - 16;
    let mut bytes = Vec::new();
    f.take((MAX + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX,
        "attachment exceeds 25 MiB encrypted size limit"
    );
    static PRIVATE: OnceLock<Regex> = OnceLock::new();
    if PRIVATE
        .get_or_init(|| Regex::new(r#""type"\s*:\s*"agent-mail-(?:key|agent)""#).unwrap())
        .is_match(&bytes)
    {
        bail!(
            "{} is an Agent Mail key or agent file and is not sent",
            path.file_name().unwrap_or_default().to_string_lossy()
        )
    }
    Ok(bytes)
}
pub fn write_attachment(path: &Path, bytes: &[u8], files: Option<&Files>) -> Result<()> {
    if let Some(m) = files {
        m.dir.write(m.relative(path)?, bytes)?
    } else {
        fs::write(path, bytes).context("cannot write attachment")?
    }
    Ok(())
}
