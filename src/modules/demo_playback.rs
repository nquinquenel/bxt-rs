//! Playing multiple demos at once.

use std::ffi::{CStr, OsStr};
use std::path::{Path, PathBuf};

use byte_slice_cast::AsSliceOf;

use super::commands::Command;
use super::Module;
use crate::handler;
use crate::hooks::engine::{self, con_print, prepend_command};
use crate::utils::*;

pub struct DemoPlayback;
impl Module for DemoPlayback {
    fn name(&self) -> &'static str {
        "Multiple demo playback"
    }

    fn description(&self) -> &'static str {
        "Playing multiple demos at once."
    }

    fn commands(&self) -> &'static [&'static Command] {
        static COMMANDS: &[&Command] = &[&BXT_PLAY_RUN, &BXT_PLAY_FOLDER];
        COMMANDS
    }

    fn is_enabled(&self, marker: MainThreadMarker) -> bool {
        engine::cls_demos.is_set(marker)
            && engine::com_gamedir.is_set(marker)
            && engine::Cbuf_InsertText.is_set(marker)
            && engine::Host_NextDemo.is_set(marker)
    }
}

static DEMOS: MainThreadRefCell<Vec<Vec<u8>>> = MainThreadRefCell::new(Vec::new());

static BXT_PLAY_RUN: Command = Command::new(
    b"bxt_play_run\0",
    handler!(
        "bxt_play_run <name>

Plays back all `name_N.dem` demos in order.",
        play_run as fn(_, _)
    ),
);

static BXT_PLAY_FOLDER: Command = Command::new(
    b"bxt_play_folder\0",
    handler!(
        "bxt_play_folder <folder>
        
Plays back all demos in the folder in alphabetic order.",
        play_folder as fn(_, _)
    ),
);

fn play_run(marker: MainThreadMarker, prefix: PathBuf) {
    play(marker, &prefix, run_demos_by_number);
}

fn play_folder(marker: MainThreadMarker, folder: PathBuf) {
    play(marker, &folder, demos_alphabetically);
}

fn play<F, I>(marker: MainThreadMarker, name: &Path, enumerate_demos: F)
where
    F: FnOnce(&Path) -> Result<I, String>,
    I: DoubleEndedIterator<Item = PathBuf>,
{
    if !DemoPlayback.is_enabled(marker) {
        return;
    }

    DEMOS.borrow_mut(marker).clear();

    let game_dir = Path::new(
        unsafe { CStr::from_ptr(engine::com_gamedir.get(marker).cast()) }
            .to_str()
            .unwrap(),
    );
    let mut full_prefix: PathBuf = game_dir.into();
    full_prefix.push(name);

    let paths = match enumerate_demos(&full_prefix) {
        Ok(paths) => paths,
        Err(err) => {
            con_print(marker, &format!("Error: {err}.\n"));
            return;
        }
    };

    let paths = paths.map(|path| {
        path.strip_prefix(game_dir)
            .map(|path| path.to_owned())
            .unwrap_or(path)
    });

    queue_for_playing(marker, paths);
}

fn demos_in_folder(dir: &Path) -> Result<impl Iterator<Item = PathBuf>, String> {
    let files = dir
        .read_dir()
        .map_err(|_| format!("could not open directory {}", dir.to_string_lossy()))?;
    let mut demos = Vec::new();
    for entry in files {
        let entry = entry.map_err(|err| format!("reading {}: {err}", dir.display()))?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dem"))
            && path
                .metadata()
                .map_err(|err| format!("{}: {err}", path.display()))?
                .is_file()
        {
            demos.push(path);
        }
    }
    Ok(demos.into_iter())
}

fn run_demos_by_number(prefix: &Path) -> Result<impl DoubleEndedIterator<Item = PathBuf>, String> {
    let name_prefix = match prefix.file_name() {
        Some(prefix) => {
            format!(
                "{}_",
                prefix
                    .to_str()
                    .ok_or_else(|| "the name contains invalid characters".to_string())?
            )
        }
        None => "".into(),
    };

    let dir = prefix.parent().unwrap();
    let mut demos = Vec::new();
    for path in demos_in_folder(dir)? {
        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| format!("invalid demo filename {}", path.display()))?;
        if let Some(number) = stem
            .strip_prefix(&name_prefix)
            .and_then(|n| n.parse::<usize>().ok())
        {
            demos.push((path, number));
        }
    }

    demos.sort_unstable_by(|(a, i), (b, j)| i.cmp(j).then_with(|| a.cmp(b)));

    Ok(demos.into_iter().map(|(path, _)| path))
}

fn demos_alphabetically(dir: &Path) -> Result<impl DoubleEndedIterator<Item = PathBuf>, String> {
    let mut demos: Vec<PathBuf> = demos_in_folder(dir)?.collect();
    demos.sort_unstable();
    Ok(demos.into_iter())
}

pub fn queue_for_playing(
    marker: MainThreadMarker,
    paths: impl DoubleEndedIterator<Item = PathBuf>,
) {
    let batch = match prepare_batch(paths) {
        Ok(batch) if batch.is_empty() => {
            con_print(marker, "Error: no demos found.\n");
            return;
        }
        Ok(batch) => batch,
        Err(err) => {
            con_print(marker, &format!("Error: {err}.\n"));
            return;
        }
    };
    let count = batch.len();
    DEMOS.borrow_mut(marker).extend(batch);
    con_print(marker, &format!("Playing {count} demos.\n"));
    set_next_demo(marker);
    prepend_command(marker, "demos\n");
}

fn prepare_batch(paths: impl DoubleEndedIterator<Item = PathBuf>) -> Result<Vec<Vec<u8>>, String> {
    let mut demos = Vec::new();
    for mut path in paths.rev() {
        // find_demos() already returns files with .dem extensions. We can strip them, but only if
        // there's no second extension: in that case, playdemo won't append .dem for us.
        let stem = path
            .file_stem()
            .ok_or_else(|| format!("invalid name {}", path.display()))?;
        if Path::new(stem).extension().is_none() && path.extension() == Some(OsStr::new("dem")) {
            path.set_extension("");
        }

        debug!("Demo filename: {:?}", path);

        let demo = path
            .into_os_string()
            .into_string()
            .map_err(|_| "invalid demo filename")?;

        // We have 16 * 32 = 512 bytes of storage in the cls.demos array.
        if demo.len() >= 512 {
            return Err(format!("filename {demo} is longer than 511 bytes"));
        }

        let mut demo = demo.into_bytes();
        demo.push(0); // Add a trailing null-byte.
        demos.push(demo);
    }

    Ok(demos)
}

#[test]
fn validate_batch_before_installing_it() {
    assert!(prepare_batch([PathBuf::from("a".repeat(512)), "ok.dem".into()].into_iter()).is_err());
    let batch =
        prepare_batch([PathBuf::from("a.dem"), "b.1.dem".into(), "c.DEM".into()].into_iter())
            .unwrap();
    assert_eq!(
        batch,
        [b"c.DEM\0".to_vec(), b"b.1.dem\0".to_vec(), b"a\0".to_vec()]
    );
}

pub fn set_next_demo(marker: MainThreadMarker) {
    let mut demos = DEMOS.borrow_mut(marker);

    unsafe {
        // Safety: no engine functions are called while the reference is active.
        let cls_demos = &mut *engine::cls_demos.get(marker);

        match demos.pop() {
            Some(demo) => {
                // Zero the whole array out so we don't have to deal with tracking the final byte.
                cls_demos.demos.fill([0; 16]);

                // Fill the startdemos array with the next demo name and set the next demo as
                // the first one.
                cls_demos.demonum = 0;

                let demo = demo.as_slice_of().unwrap();
                for (i, chunk) in demo.chunks(cls_demos.demos[0].len()).enumerate() {
                    cls_demos.demos[i][..chunk.len()].copy_from_slice(chunk);
                }
            }
            None => {
                cls_demos.demonum = -1;
                cls_demos.demos[0][0] = 0;
            }
        }
    }
}
