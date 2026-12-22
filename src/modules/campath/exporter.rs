use std::io::{BufWriter, Write};
use std::path::Path;

use super::camio::{CamIO, ViewInfoCamIO};
use super::common::ViewInfo;

#[derive(Clone)]
pub struct Exporter {
    filename: String,
    data: CamIO,
}

impl Exporter {
    pub fn new(filename: String) -> Self {
        Self {
            filename,
            data: CamIO {
                campaths: Vec::new(),
            },
        }
    }

    fn header(&self) -> String {
        "\
advancedfx Cam
version 2
channels time xPosition yPosition zPositon xRotation yRotation zRotation fov
DATA
"
        .to_string()
    }

    pub fn append_entry(
        &mut self,
        time: f64,
        vieworg: glam::Vec3,
        viewangles: glam::Vec3,
        fov: f32,
    ) -> &Self {
        self.data.campaths.push(ViewInfoCamIO {
            viewinfo: ViewInfo {
                vieworg,
                viewangles,
            },
            time,
            fov,
        });
        self
    }

    fn entry_to_string(&self, idx: usize) -> String {
        let curr = self.data.campaths[idx];
        format!(
            "{} {} {} {} {} {} {} {}\n",
            curr.time,
            curr.viewinfo.vieworg[0],
            curr.viewinfo.vieworg[1],
            curr.viewinfo.vieworg[2],
            curr.viewinfo.viewangles[0],
            curr.viewinfo.viewangles[1],
            curr.viewinfo.viewangles[2],
            curr.fov
        )
    }

    pub fn write(&self) -> std::io::Result<()> {
        let path = Path::new(&self.filename);
        // One active export per process. Never overwrite another writer's temporary file.
        let tmp = path.with_extension(format!("cam.{}.tmp", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = (|| {
            let mut writer = BufWriter::new(file);
            writer.write_all(self.header().as_bytes())?;
            for idx in 0..self.data.campaths.len() {
                writer.write_all(self.entry_to_string(idx).as_bytes())?;
            }
            writer.flush()?;
            drop(writer);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }
}

#[test]
fn shorter_export_replaces_all_rows() {
    let dir = std::env::temp_dir().join(format!("bxt-cam-test-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("test.cam");
    let mut export = Exporter::new(path.to_str().unwrap().into());
    export.append_entry(0., glam::Vec3::ZERO, glam::Vec3::ZERO, 90.);
    let short = export.clone();
    export.append_entry(1., glam::Vec3::ZERO, glam::Vec3::ZERO, 90.);
    export.write().unwrap();
    short.write().unwrap();
    let data = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert_eq!(data, short.header() + short.entry_to_string(0).as_str());
}
