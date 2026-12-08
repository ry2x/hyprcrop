use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, BufWriter, ErrorKind, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use image::{ImageFormat, RgbaImage};
use nix::{
    errno::Errno,
    unistd::{PathconfVar, pathconf},
};
use tempfile::{NamedTempFile, PersistError};

use crate::domain::error::{AppError, Result};

pub(crate) fn save_png(image: &RgbaImage, preferred: &Path) -> Result<PathBuf> {
    save_png_with(image, preferred, |pending, path| {
        pending.persist_noclobber(path)
    })
}

fn save_png_with(
    image: &RgbaImage,
    preferred: &Path,
    mut persist: impl FnMut(NamedTempFile, &Path) -> std::result::Result<File, PersistError>,
) -> Result<PathBuf> {
    let dir = preferred
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|error| AppError::FileSystem(dir.to_path_buf(), error))?;

    // Encode once so collisions can retry without re-encoding.
    let mut pending = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .map_err(|error| AppError::FileSystem(dir.to_path_buf(), error))?;
    write_png(image, pending.as_file_mut(), preferred)?;

    let stem = preferred.file_stem().unwrap_or_else(|| OsStr::new(""));
    let mut path = preferred.to_path_buf();
    let mut suffix = 1_u64;
    let mut staged = Some(pending);
    let mut name_max = None;
    loop {
        if let Some(pending) = staged.take() {
            match persist(pending, &path) {
                Ok(_) => return Ok(path),
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                    staged = Some(error.file);
                }
                Err(error)
                    if matches!(
                        Errno::from_raw(error.error.raw_os_error().unwrap_or_default()),
                        Errno::EOPNOTSUPP | Errno::EPERM | Errno::ENOSYS | Errno::EXDEV
                    ) =>
                {
                    // Exclusive creation is available on some filesystems that lack no-replace
                    // rename and hard links. Release the staging space before encoding again.
                    error
                        .file
                        .close()
                        .map_err(|error| AppError::FileSystem(path.clone(), error))?;
                    continue;
                }
                Err(error) => return Err(AppError::FileSystem(path, error.error)),
            }
        } else if write_exclusively(&path, |target| write_png(image, target, &path))? {
            return Ok(path);
        }

        let limit = match name_max {
            Some(limit) => limit,
            None => {
                let limit = pathconf(dir, PathconfVar::NAME_MAX)
                    .map_err(|error| AppError::FileSystem(dir.to_path_buf(), error.into()))?
                    .map_or(usize::MAX, |limit| limit as usize);
                name_max = Some(limit);
                limit
            }
        };
        let ending = format!("-{suffix}.png");
        let max_stem = limit.checked_sub(ending.len()).ok_or_else(|| {
            AppError::FileSystem(
                path.clone(),
                io::Error::from_raw_os_error(Errno::ENAMETOOLONG as i32),
            )
        })?;
        let stem_end = stem.to_str().map_or_else(
            || stem.as_bytes().len().min(max_stem),
            |utf8| utf8.floor_char_boundary(max_stem),
        );
        let mut filename = OsStr::from_bytes(&stem.as_bytes()[..stem_end]).to_os_string();
        filename.push(ending);
        path.set_file_name(filename);
        suffix += 1;
    }
}

fn write_png(image: &RgbaImage, target: &mut File, path: &Path) -> Result<()> {
    let mut writer = BufWriter::new(target);
    image.write_to(&mut writer, ImageFormat::Png)?;
    writer
        .flush()
        .map_err(|error| AppError::FileSystem(path.to_path_buf(), error))
}

fn write_exclusively(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<bool> {
    let mut target = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(AppError::FileSystem(path.to_path_buf(), error)),
    };
    if let Err(error) = write(&mut target) {
        // A different process may have replaced the name while we were writing.
        if let (Ok(opened), Ok(named)) = (target.metadata(), path.symlink_metadata())
            && (opened.dev(), opened.ino()) == (named.dev(), named.ino())
        {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    Ok(true)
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
    fn long_png_names_fit_numbered_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let limit = pathconf(dir.path(), PathconfVar::NAME_MAX)
            .unwrap()
            .unwrap() as usize;
        let screenshot = RgbaImage::from_pixel(2, 2, Rgba([4, 5, 6, 255]));
        let ascii_stem = "a".repeat(limit - 4);
        let utf8_stem = format!("{}€", "b".repeat(limit - 7));
        for (stem, single_digit_prefix) in [(&ascii_stem, limit - 6), (&utf8_stem, limit - 7)] {
            let preferred = dir.path().join(format!("{stem}.png"));
            assert_eq!(preferred.file_name().unwrap().as_bytes().len(), limit);
            assert_eq!(save_png(&screenshot, &preferred).unwrap(), preferred);

            for suffix in 1..=10 {
                let prefix = &stem[..if suffix < 10 {
                    single_digit_prefix
                } else {
                    limit - 7
                }];
                let saved = save_png(&screenshot, &preferred).unwrap();
                assert_eq!(saved, dir.path().join(format!("{prefix}-{suffix}.png")));
            }
            assert_eq!(image::open(preferred).unwrap().into_rgba8(), screenshot);
        }
    }

    #[test]
    fn numbered_png_name_preserves_non_utf8_bytes_when_they_fit() {
        let dir = tempfile::tempdir().unwrap();
        let preferred = dir.path().join(OsStr::from_bytes(b"photo\xff.png"));
        let screenshot = RgbaImage::new(2, 2);
        fs::write(&preferred, b"existing").unwrap();

        let saved = save_png(&screenshot, &preferred).unwrap();

        assert_eq!(
            saved,
            dir.path().join(OsStr::from_bytes(b"photo\xff-1.png"))
        );
        assert_eq!(fs::read(preferred).unwrap(), b"existing");
    }

    #[test]
    fn exclusive_write_removes_incomplete_png_after_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screenshot.png");

        let error = write_exclusively(&path, |target| {
            target.write_all(b"partial data")?;
            Err(io::Error::other("simulated write failure").into())
        })
        .unwrap_err();

        assert!(
            matches!(error, AppError::Io(error) if error.to_string() == "simulated write failure")
        );
        assert!(!path.exists());
    }

    #[test]
    fn exclusive_write_leaves_replacement_file_after_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screenshot.png");

        let error = write_exclusively(&path, |target| {
            target.write_all(b"partial data")?;
            fs::remove_file(&path)?;
            fs::write(&path, b"replacement")?;
            Err(io::Error::other("simulated write failure").into())
        })
        .unwrap_err();

        assert!(
            matches!(error, AppError::Io(error) if error.to_string() == "simulated write failure")
        );
        assert_eq!(fs::read(path).unwrap(), b"replacement");
    }

    #[test]
    fn simultaneous_png_saves_preserve_every_screenshot() {
        check_simultaneous_saves(save_png);
    }

    #[test]
    fn simultaneous_png_saves_use_exclusive_creation_when_persist_is_unsupported() {
        check_simultaneous_saves(|image, preferred| {
            save_png_with(image, preferred, |pending, _path| {
                Err(PersistError {
                    error: io::Error::from_raw_os_error(Errno::EPERM as i32),
                    file: pending,
                })
            })
        });
    }

    fn check_simultaneous_saves(save: impl Fn(&RgbaImage, &Path) -> Result<PathBuf> + Sync) {
        const CAPTURES: u8 = 8;
        let dir = tempfile::tempdir().unwrap();
        let preferred = dir.path().join("screenshot.png");
        let start = Barrier::new(usize::from(CAPTURES));

        let saved = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..CAPTURES)
                .map(|red| {
                    let (preferred, start, save) = (&preferred, &start, &save);
                    scope.spawn(move || {
                        let screenshot = RgbaImage::from_pixel(2, 2, Rgba([red, 0, 0, 255]));
                        start.wait();
                        let saved = save(&screenshot, preferred).unwrap();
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
