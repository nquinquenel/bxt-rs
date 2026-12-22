//! Bridging to a `.hltas` on disk.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use color_eyre::eyre::{self, Context};
use hltas::HLTAS;

use super::watcher::Watcher;

pub struct Bridge {
    path: PathBuf,
    watcher: Option<Watcher>,

    write_thread_handle: Option<JoinHandle<()>>,
    cvar_pair: Arc<(Mutex<Option<Request>>, Condvar)>,
    mirror: Arc<Mutex<Mirror>>,
}

#[derive(Default)]
struct Mirror {
    contents: Vec<u8>,
    // Advance only for edits accepted from outside the application. Consecutive
    // writes queued by this editor are still allowed to replace each other.
    revision: u64,
}

struct Pending {
    script: HLTAS,
    revision: u64,
}

enum Request {
    Stop(Option<Pending>),
    Write(Pending),
}

fn write_first_version(path: &Path, script: &HLTAS) -> eyre::Result<Vec<u8>> {
    let mut contents = Vec::new();
    script.to_writer(&mut contents)?;
    // Create the target .hltas file. If the file already exists, rename it, and try again.
    let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let mut stem = path.file_stem().unwrap_or_default().to_owned();
            stem.push("-backup.hltas");
            let backup_name = path.with_file_name(stem);

            trace!(
                "{} already exists, renaming it to {}",
                path.to_string_lossy(),
                backup_name.to_string_lossy(),
            );

            fs::rename(path, &backup_name).context("could not rename {path} to {backup_name}")?;

            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .context("could not open {path}")?
        }
        Err(err) => return Err(err).context("could not open {path}"),
    };

    file.write_all(&contents)?;
    file.flush()?;
    Ok(contents)
}

fn replace_mirror(
    path: &Path,
    tmp: &Path,
    pending: Pending,
    mirror: &Mutex<Mirror>,
) -> eyre::Result<()> {
    let mut contents = Vec::new();
    pending.script.to_writer(&mut contents)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(tmp)?;
    let result = (|| -> eyre::Result<()> {
        file.write_all(&contents)?;
        file.flush()?;
        drop(file);

        // An external save may have happened since the request, even if the
        // polling watcher has not reported it yet.
        let on_disk = fs::read(path)?;
        let mut current = mirror.lock().unwrap();
        if current.revision != pending.revision || on_disk != current.contents {
            eyre::bail!("bridged script changed externally, keeping the on-disk version");
        }
        fs::rename(tmp, path)?;
        current.contents = contents;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

// Writing the file happens on a separate thread because for larger scripts it will block for
// noticeable amounts of time.
fn write_thread(
    path: PathBuf,
    cvar_pair: Arc<(Mutex<Option<Request>>, Condvar)>,
    mirror: Arc<Mutex<Mirror>>,
) {
    // Instead of writing directly to the bridged script, we write to a temp file and then rename.
    // This is because for larger scripts the writing takes long enough that the filesystem watcher
    // detects it twice, which we don't want. The rename strategy avoids that.
    let mut tmp_path = path.clone();
    let mut tmp_file_name = path.file_name().unwrap().to_owned();
    tmp_file_name.push(format!(".{}.tmp", std::process::id()));
    tmp_path.set_file_name(&tmp_file_name);

    let (lock, cvar) = &*cvar_pair;

    let mut request = lock.lock().unwrap();
    loop {
        let (script, stop) = match request.take() {
            None => {
                request = cvar.wait(request).unwrap();
                continue;
            }
            Some(Request::Stop(None)) => break,
            Some(Request::Stop(Some(script))) => (script, true),
            Some(Request::Write(script)) => (script, false),
        };
        drop(request);

        if let Err(err) = replace_mirror(&path, &tmp_path, script, &mirror) {
            warn!("Error updating bridged .hltas: {err:?}");
        }
        if stop {
            break;
        }
        request = lock.lock().unwrap();
    }
}

impl Bridge {
    pub fn with_project_path(project_path: &Path, script: &HLTAS) -> Self {
        let mut stem = project_path.file_stem().unwrap_or_default().to_owned();
        stem.push("-bridged.hltas");
        let path = project_path.with_file_name(stem);

        let (watcher, contents) = match write_first_version(&path, script) {
            Ok(contents) => (Some(Watcher::new(path.clone())), contents),
            Err(err) => {
                warn!("Error creating bridged .hltas, disabling bridge: {err:?}");
                (None, Vec::new())
            }
        };
        let cvar_pair = Arc::new((Mutex::new(None), Condvar::new()));
        let mirror = Arc::new(Mutex::new(Mirror {
            contents,
            revision: 0,
        }));
        let write_thread_handle = {
            let path = path.clone();
            let cvar_pair = cvar_pair.clone();
            let mirror = mirror.clone();
            thread::Builder::new()
                .name(format!(
                    "HLTAS Bridge Writer for {}",
                    path.to_string_lossy()
                ))
                .spawn(move || write_thread(path, cvar_pair, mirror))
                .unwrap()
        };

        Self {
            path,
            watcher,

            write_thread_handle: Some(write_thread_handle),
            cvar_pair,
            mirror,
        }
    }

    pub fn new_script(&mut self) -> Option<HLTAS> {
        if !self.watcher.as_ref()?.has_changed() {
            return None;
        }

        let mut mirror = self.mirror.lock().unwrap();
        trace!("reading updated bridged .hltas");

        let _span = info_span!("bridge reading script").entered();

        match fs::read_to_string(&self.path) {
            Ok(input) if input.as_bytes() == mirror.contents.as_slice() => None,
            Ok(input) => match HLTAS::from_str(&input) {
                Ok(script) => {
                    mirror.contents = input.into_bytes();
                    mirror.revision = mirror.revision.wrapping_add(1);
                    Some(script)
                }
                Err(err) => {
                    warn!("Error parsing bridged .hltas: {err:?}");
                    None
                }
            },
            Err(err) => {
                warn!("Error reading bridged .hltas: {err:?}");
                None
            }
        }
    }

    pub fn update_on_disk(&mut self, new_script: HLTAS) {
        if self.watcher.is_none() {
            return;
        }

        let (lock, cvar) = &*self.cvar_pair;
        let mut request = lock.lock().unwrap();
        let revision = self.mirror.lock().unwrap().revision;
        *request = Some(Request::Write(Pending {
            script: new_script,
            revision,
        }));
        cvar.notify_one();
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Ask the write thread to exit and wait for it. So that if we close the TAS editor and
        // reopen the same file, there's no possibility of an awkward race condition and non-working
        // bridge.
        let (lock, cvar) = &*self.cvar_pair;
        {
            let mut request = lock.lock().unwrap();
            let pending = match request.take() {
                Some(Request::Write(script)) => Some(script),
                _ => None,
            };
            *request = Some(Request::Stop(pending));
            cvar.notify_one();
        }

        // For whatever reason, on Windows, when quitting the game with the TAS editor open, the
        // join() panics.
        let handle = self.write_thread_handle.take().unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            handle.join().unwrap();
        }));
    }
}
