use std::{
    ffi::OsStr,
    fs::{self, Permissions},
    io::{BufWriter, ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use image::{ImageFormat, RgbaImage};

use crate::domain::error::{AppError, Result};

pub(crate) fn save_png(image: &RgbaImage, preferred: &Path) -> Result<PathBuf> {
    let dir = preferred
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|error| AppError::FileSystem(dir.to_path_buf(), error))?;

    // Encode once, then publish the complete PNG without replacing any existing file.
    let mut pending = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .map_err(|error| AppError::FileSystem(dir.to_path_buf(), error))?;
    let mut writer = BufWriter::new(pending.as_file_mut());
    image.write_to(&mut writer, ImageFormat::Png)?;
    writer
        .flush()
        .map_err(|error| AppError::FileSystem(preferred.to_path_buf(), error))?;
    drop(writer);

    let stem = preferred.file_stem().unwrap_or_else(|| OsStr::new(""));
    let mut path = preferred.to_path_buf();
    let mut suffix = 1_u64;
    loop {
        match pending.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                pending = error.file;
                let mut filename = stem.to_os_string();
                filename.push(format!("-{suffix}.png"));
                path.set_file_name(filename);
                suffix += 1;
            }
            Err(error) => return Err(AppError::FileSystem(path, error.error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use std::sync::Barrier;

    #[test]
    fn save_png_preserves_existing_png() {
        let dir = tempfile::tempdir().unwrap();
        let preferred = dir.path().join("screenshot.png");
        let original = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 255]));
        let screenshot = RgbaImage::from_pixel(2, 2, Rgba([4, 5, 6, 255]));
        original.save(&preferred).unwrap();
        let original_bytes = fs::read(&preferred).unwrap();

        let saved = save_png(&screenshot, &preferred).unwrap();

        assert_eq!(saved, dir.path().join("screenshot-1.png"));
        assert_eq!(fs::read(&preferred).unwrap(), original_bytes);
        assert_eq!(image::open(saved).unwrap().into_rgba8(), screenshot);
    }

    #[test]
    fn simultaneous_png_saves_preserve_every_screenshot() {
        const CAPTURES: u8 = 8;
        let dir = tempfile::tempdir().unwrap();
        let preferred = dir.path().join("screenshot.png");
        let start = Barrier::new(usize::from(CAPTURES));

        let saved = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..CAPTURES)
                .map(|red| {
                    let (preferred, start) = (&preferred, &start);
                    scope.spawn(move || {
                        let screenshot = RgbaImage::from_pixel(2, 2, Rgba([red, 0, 0, 255]));
                        start.wait();
                        let saved = save_png(&screenshot, preferred).unwrap();
                        (saved, screenshot)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });

        let paths: std::collections::HashSet<_> = saved.iter().map(|(path, _)| path).collect();
        assert_eq!(paths.len(), usize::from(CAPTURES));
        assert!(paths.contains(&preferred));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            usize::from(CAPTURES)
        );
        for (path, screenshot) in saved {
            assert_eq!(image::open(path).unwrap().into_rgba8(), screenshot);
        }
    }
}
