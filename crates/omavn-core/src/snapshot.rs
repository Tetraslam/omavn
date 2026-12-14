//! Save snapshots: restore points for a game's saves.
//!
//! A snapshot is one `.tar.gz` in `<data>/save-snapshots/<game>/` holding
//! every folder [`saves::find`] reports, plus a small JSON header saying
//! where each folder lives. Locations are stored relative to the game's
//! directory (prefix, game files) or to `$HOME` (`~/.renpy`), so a
//! snapshot still restores after the game is removed and installed again.
//!
//! omavn takes one before each play session (only when the saves changed
//! since the last one), before `omavn remove`, and before a restore, so
//! there is always a way back. Snapshots taken on request are never pruned.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::library::Game;
use crate::paths::Paths;
use crate::saves;

const HEADER: &str = "omavn-snapshot.json";
const EXT: &str = ".tar.gz";
/// Automatic snapshots (before playing, before a restore) kept per game.
pub const KEEP_AUTOMATIC: usize = 10;

/// Why a snapshot was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// `omavn saves <game> --backup`.
    Manual,
    /// Before a play session.
    Play,
    /// Before `omavn remove`.
    Remove,
    /// Before `omavn saves --restore` replaced the saves.
    Restore,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Play => "play",
            Self::Remove => "remove",
            Self::Restore => "restore",
        }
    }

    fn automatic(self) -> bool {
        matches!(self, Self::Play | Self::Restore)
    }
}

/// What a saved folder's path is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Base {
    /// The game's directory (`games/<id>/`): its prefix and files.
    Game,
    /// The user's home (`~/.renpy/...`).
    Home,
    /// An absolute path.
    Root,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Location {
    pub base: Base,
    pub path: PathBuf,
}

impl Location {
    fn of(paths: &Paths, game: &Game, dir: &Path) -> Self {
        if let Ok(rel) = dir.strip_prefix(game.dir(paths)) {
            return Self {
                base: Base::Game,
                path: rel.to_path_buf(),
            };
        }
        if let Some(home) = home()
            && let Ok(rel) = dir.strip_prefix(&home)
        {
            return Self {
                base: Base::Home,
                path: rel.to_path_buf(),
            };
        }
        Self {
            base: Base::Root,
            path: dir.to_path_buf(),
        }
    }

    /// Where this folder goes for `game`.
    pub fn resolve(&self, paths: &Paths, game: &Game) -> Result<PathBuf> {
        let safe = |p: &Path| p.components().all(|c| matches!(c, Component::Normal(_)));
        let out = match self.base {
            Base::Game if safe(&self.path) => game.dir(paths).join(&self.path),
            Base::Home if safe(&self.path) => home().context("HOME is not set")?.join(&self.path),
            Base::Root if self.path.is_absolute() => self.path.clone(),
            _ => bail!("snapshot has an unsafe path: {}", self.path.display()),
        };
        Ok(out)
    }
}

/// A snapshot on disk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    /// File name without `.tar.gz`, e.g. `20261214-103000-play`.
    pub id: String,
    #[serde(skip_deserializing)]
    pub path: PathBuf,
    /// The game it was taken from.
    pub game: String,
    #[serde(with = "time::serde::rfc3339")]
    pub taken_at: time::OffsetDateTime,
    pub reason: Reason,
    pub folders: Vec<Location>,
    pub files: usize,
    pub bytes: u64,
    /// Hash of every file's path, size, and contents, to skip snapshots
    /// when nothing changed.
    pub fingerprint: String,
}

pub fn dir(paths: &Paths, game_id: &str) -> PathBuf {
    paths.data.join("save-snapshots").join(game_id)
}

/// The game's snapshots, newest first.
pub fn list(paths: &Paths, game_id: &str) -> Result<Vec<Snapshot>> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir(paths, game_id)) else {
        return Ok(out);
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.to_string_lossy().ends_with(EXT)
            && let Ok(s) = read_header(&p)
        {
            out.push(s);
        }
    }
    out.sort_by(|a, b| b.taken_at.cmp(&a.taken_at).then(b.id.cmp(&a.id)));
    Ok(out)
}

/// Snapshot the game's saves. `None` when it has no saves yet, or when
/// `only_if_changed` and they match the newest snapshot.
pub fn take(
    paths: &Paths,
    game: &Game,
    reason: Reason,
    only_if_changed: bool,
) -> Result<Option<Snapshot>> {
    let folders = saves::find(paths, game);
    if folders.is_empty() {
        return Ok(None);
    }
    let (fingerprint, files, bytes) = fingerprint(&folders)?;
    if files == 0 {
        return Ok(None);
    }
    let existing = list(paths, &game.id)?;
    if only_if_changed
        && existing
            .first()
            .is_some_and(|s| s.fingerprint == fingerprint)
    {
        return Ok(None);
    }

    let now = time::OffsetDateTime::now_utc();
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let out_dir = dir(paths, &game.id);
    fs::create_dir_all(&out_dir)?;
    let mut id = format!("{stamp}-{}", reason.name());
    let mut n = 2;
    while out_dir.join(format!("{id}{EXT}")).exists() {
        id = format!("{stamp}-{}-{n}", reason.name());
        n += 1;
    }
    let path = out_dir.join(format!("{id}{EXT}"));
    let snap = Snapshot {
        id,
        path: path.clone(),
        game: game.id.clone(),
        taken_at: now,
        reason,
        folders: folders
            .iter()
            .map(|f| Location::of(paths, game, f))
            .collect(),
        files,
        bytes,
        fingerprint,
    };

    let tmp = out_dir.join(format!(".{}.tmp", snap.id));
    let write = || -> Result<()> {
        let gz = GzEncoder::new(fs::File::create(&tmp)?, Compression::default());
        let mut tar = tar::Builder::new(gz);
        tar.follow_symlinks(false);
        let header = serde_json::to_vec_pretty(&snap)?;
        let mut h = tar::Header::new_gnu();
        h.set_size(header.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(now.unix_timestamp().max(0) as u64);
        tar.append_data(&mut h, HEADER, header.as_slice())?;
        for (i, folder) in folders.iter().enumerate() {
            tar.append_dir_all(format!("saves/{i}"), folder)
                .with_context(|| format!("reading {}", folder.display()))?;
        }
        tar.into_inner()?.finish()?.sync_all()?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &path)?;
    if reason.automatic() {
        prune(paths, &game.id)?;
    }
    Ok(Some(snap))
}

/// Drop automatic snapshots beyond the newest [`KEEP_AUTOMATIC`].
fn prune(paths: &Paths, game_id: &str) -> Result<()> {
    for old in list(paths, game_id)?
        .into_iter()
        .filter(|s| s.reason.automatic())
        .skip(KEEP_AUTOMATIC)
    {
        fs::remove_file(&old.path)?;
    }
    Ok(())
}

/// Find a snapshot by id, unique id prefix, or path to a snapshot file
/// (e.g. one kept from a game installed under another id). `None` picks
/// the newest.
pub fn resolve(paths: &Paths, game: &Game, query: Option<&str>) -> Result<Snapshot> {
    let snaps = list(paths, &game.id)?;
    let Some(q) = query else {
        return snaps.into_iter().next().with_context(|| {
            format!(
                "{} has no snapshots yet (take one with: omavn saves {} --backup)",
                game.title, game.id
            )
        });
    };
    if let Some(s) = snaps.iter().find(|s| s.id == q) {
        return Ok(s.clone());
    }
    let hits: Vec<&Snapshot> = snaps.iter().filter(|s| s.id.starts_with(q)).collect();
    match hits.as_slice() {
        [one] => return Ok((*one).clone()),
        [] => {}
        many => {
            let ids: Vec<&str> = many.iter().map(|s| s.id.as_str()).collect();
            bail!("`{q}` matches several snapshots: {}", ids.join(", "))
        }
    }
    let p = Path::new(q);
    if p.is_file() {
        return read_header(p);
    }
    bail!(
        "no snapshot `{q}` for {} (see: omavn saves {} --history)",
        game.id,
        game.id
    )
}

/// What a restore did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Restored {
    pub snapshot: String,
    pub folders: Vec<PathBuf>,
    pub files: usize,
    /// Snapshot of the saves it replaced, if there were any.
    pub previous: Option<String>,
}

/// Put a snapshot's saves back. The current saves are snapshotted first,
/// then each folder in the snapshot is replaced by its saved copy.
pub fn restore(paths: &Paths, game: &Game, snap: &Snapshot) -> Result<Restored> {
    let dests: Vec<PathBuf> = snap
        .folders
        .iter()
        .map(|l| l.resolve(paths, game))
        .collect::<Result<_>>()?;
    let previous = take(paths, game, Reason::Restore, true)?.map(|s| s.id);

    // Extract next to each destination first, then swap, so a corrupt
    // archive can't leave the saves half-replaced.
    let staged: Vec<PathBuf> = dests
        .iter()
        .map(|d| {
            let name = d.file_name().unwrap_or_default().to_string_lossy();
            d.with_file_name(format!(".{name}.omavn-restore"))
        })
        .collect();
    let result = (|| -> Result<usize> {
        for s in &staged {
            if s.exists() {
                fs::remove_dir_all(s)?;
            }
            fs::create_dir_all(s)?;
        }
        let mut files = 0;
        let mut tar = tar::Archive::new(GzDecoder::new(fs::File::open(&snap.path)?));
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.into_owned();
            let mut comps = name.components();
            if comps.next() != Some(Component::Normal("saves".as_ref())) {
                continue;
            }
            let Some(i) = comps
                .next()
                .and_then(|c| c.as_os_str().to_str()?.parse::<usize>().ok())
                .filter(|i| *i < staged.len())
            else {
                bail!("snapshot has an unexpected entry: {}", name.display());
            };
            let rel = comps.as_path();
            if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
                bail!("snapshot has an unsafe entry: {}", name.display());
            }
            let target = staged[i].join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if entry.header().entry_type().is_file() {
                files += 1;
            }
            entry.unpack(&target)?;
        }
        Ok(files)
    })();
    let files = match result {
        Ok(n) => n,
        Err(e) => {
            for s in &staged {
                let _ = fs::remove_dir_all(s);
            }
            return Err(e.context(format!("restoring {}", snap.path.display())));
        }
    };
    for (s, d) in staged.iter().zip(&dests) {
        if d.exists() {
            fs::remove_dir_all(d)?;
        }
        fs::rename(s, d)?;
    }
    Ok(Restored {
        snapshot: snap.id.clone(),
        folders: dests,
        files,
        previous,
    })
}

fn read_header(path: &Path) -> Result<Snapshot> {
    let mut tar = tar::Archive::new(GzDecoder::new(
        fs::File::open(path).with_context(|| format!("opening {}", path.display()))?,
    ));
    let mut entry = tar
        .entries()?
        .next()
        .context("empty snapshot")?
        .context("reading snapshot")?;
    if entry.path()?.as_ref() != Path::new(HEADER) {
        bail!("{} is not an omavn snapshot", path.display());
    }
    let mut text = String::new();
    entry.read_to_string(&mut text)?;
    let mut snap: Snapshot =
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    snap.path = path.to_path_buf();
    if let Some(stem) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(EXT))
    {
        snap.id = stem.to_string();
    }
    Ok(snap)
}

/// (hash, file count, total bytes) over every file in the folders.
fn fingerprint(folders: &[PathBuf]) -> Result<(String, usize, u64)> {
    let mut hash = Sha256::new();
    let (mut files, mut bytes) = (0, 0);
    for (i, folder) in folders.iter().enumerate() {
        let walk = WalkDir::new(folder).sort_by_file_name();
        for e in walk
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            let rel = e.path().strip_prefix(folder).unwrap_or(e.path());
            let data =
                fs::read(e.path()).with_context(|| format!("reading {}", e.path().display()))?;
            hash.update(format!("{i}\0{}\0{}\0", rel.display(), data.len()).as_bytes());
            hash.update(&data);
            files += 1;
            bytes += data.len() as u64;
        }
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((hex, files, bytes))
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{Engine, Target};
    use crate::library::Runner;

    fn scratch(name: &str) -> Paths {
        let root = std::env::temp_dir().join(format!("omavn-snap-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        Paths {
            data: root.join("data"),
            cache: root.join("cache"),
            config: root.join("config"),
        }
    }

    /// A KiriKiri game through Proton that saves in AppData and in `savedata`.
    fn game(paths: &Paths, id: &str) -> Game {
        let g = Game {
            id: id.into(),
            title: "Test Game".into(),
            original_title: None,
            vndb: None,
            developers: vec![],
            engine: Engine::Kirikiri,
            runner: Runner::Proton,
            display: Default::default(),
            files: "files".into(),
            default_target: "game".into(),
            targets: vec![Target {
                id: "game".into(),
                name: "Game".into(),
                exe: "game.exe".into(),
                args: vec![],
            }],
            renpy_version: None,
            winetricks: vec![],
            env: Default::default(),
            catalog_id: None,
            notes: None,
            source: "/nowhere".into(),
            installed_at: time::OffsetDateTime::UNIX_EPOCH,
            last_played: None,
            playtime_secs: 0,
        };
        fs::create_dir_all(g.files_dir(paths)).unwrap();
        fs::write(g.files_dir(paths).join("game.exe"), b"MZ").unwrap();
        g.save(paths).unwrap();
        g
    }

    fn write(path: &Path, data: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn appdata(paths: &Paths, g: &Game) -> PathBuf {
        g.prefix(paths)
            .join("drive_c/users/steamuser/AppData/Roaming/TestDev")
    }

    #[test]
    fn no_saves_no_snapshot() {
        let paths = scratch("empty");
        let g = game(&paths, "empty");
        assert!(take(&paths, &g, Reason::Manual, false).unwrap().is_none());
        assert!(list(&paths, "empty").unwrap().is_empty());
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn snapshot_and_restore_round_trip() {
        let paths = scratch("roundtrip");
        let g = game(&paths, "roundtrip");
        let roaming = appdata(&paths, &g);
        let savedata = g.files_dir(&paths).join("savedata");
        write(&roaming.join("save/slot1.sav"), "chapter 3");
        write(&savedata.join("data0.ksd"), "kirikiri slot");

        let snap = take(&paths, &g, Reason::Manual, false).unwrap().unwrap();
        assert_eq!(snap.files, 2);
        assert_eq!(snap.folders.len(), 2);
        assert!(snap.folders.iter().all(|l| l.base == Base::Game));
        assert!(snap.path.is_file());

        // Overwrite one save, add a stray one, delete another.
        write(&roaming.join("save/slot1.sav"), "chapter 1 (oops)");
        write(&roaming.join("save/slot2.sav"), "new");
        fs::remove_file(savedata.join("data0.ksd")).unwrap();

        let back = resolve(&paths, &g, Some(&snap.id)).unwrap();
        let done = restore(&paths, &g, &back).unwrap();
        assert_eq!(done.files, 2);
        assert_eq!(
            fs::read_to_string(roaming.join("save/slot1.sav")).unwrap(),
            "chapter 3"
        );
        assert!(!roaming.join("save/slot2.sav").exists());
        assert_eq!(
            fs::read_to_string(savedata.join("data0.ksd")).unwrap(),
            "kirikiri slot"
        );
        // What was replaced is itself a snapshot, so the restore can be undone.
        let prev = done.previous.expect("replaced saves were snapshotted");
        let snaps = list(&paths, "roundtrip").unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].id, prev);
        assert_eq!(snaps[0].reason, Reason::Restore);
        // No staging folders left behind.
        assert!(
            fs::read_dir(roaming.parent().unwrap())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains("omavn-restore"))
        );
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn unchanged_saves_are_not_snapshotted_twice() {
        let paths = scratch("unchanged");
        let g = game(&paths, "unchanged");
        write(&appdata(&paths, &g).join("s.sav"), "a");
        assert!(take(&paths, &g, Reason::Play, true).unwrap().is_some());
        assert!(take(&paths, &g, Reason::Play, true).unwrap().is_none());
        write(&appdata(&paths, &g).join("s.sav"), "b");
        assert!(take(&paths, &g, Reason::Play, true).unwrap().is_some());
        assert_eq!(list(&paths, "unchanged").unwrap().len(), 2);
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn automatic_snapshots_are_pruned_manual_ones_kept() {
        let paths = scratch("prune");
        let g = game(&paths, "prune");
        write(&appdata(&paths, &g).join("s.sav"), "manual");
        let manual = take(&paths, &g, Reason::Manual, false).unwrap().unwrap();
        for i in 0..KEEP_AUTOMATIC + 3 {
            write(&appdata(&paths, &g).join("s.sav"), &format!("v{i}"));
            take(&paths, &g, Reason::Play, true).unwrap().unwrap();
        }
        let snaps = list(&paths, "prune").unwrap();
        assert_eq!(snaps.len(), KEEP_AUTOMATIC + 1);
        assert!(snaps.iter().any(|s| s.id == manual.id));
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn snapshots_survive_reinstall_and_follow_the_file() {
        let paths = scratch("reinstall");
        let g = game(&paths, "old-id");
        write(&appdata(&paths, &g).join("s.sav"), "keep me");
        let snap = take(&paths, &g, Reason::Remove, false).unwrap().unwrap();
        fs::remove_dir_all(g.dir(&paths)).unwrap();

        // Installed again under another id: restore from the file.
        let g2 = game(&paths, "new-id");
        let found = resolve(&paths, &g2, Some(&snap.path.display().to_string())).unwrap();
        restore(&paths, &g2, &found).unwrap();
        assert_eq!(
            fs::read_to_string(appdata(&paths, &g2).join("s.sav")).unwrap(),
            "keep me"
        );
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn unsafe_locations_are_refused() {
        let paths = scratch("unsafe");
        let g = game(&paths, "unsafe");
        let bad = Location {
            base: Base::Game,
            path: "../../etc".into(),
        };
        assert!(bad.resolve(&paths, &g).is_err());
        let rel_root = Location {
            base: Base::Root,
            path: "relative".into(),
        };
        assert!(rel_root.resolve(&paths, &g).is_err());
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }

    #[test]
    fn ambiguous_and_missing_ids() {
        let paths = scratch("ids");
        let g = game(&paths, "ids");
        assert!(resolve(&paths, &g, None).is_err());
        write(&appdata(&paths, &g).join("s.sav"), "a");
        let a = take(&paths, &g, Reason::Manual, false).unwrap().unwrap();
        let b = take(&paths, &g, Reason::Manual, false).unwrap().unwrap();
        assert_ne!(a.id, b.id);
        let common = &a.id[..8];
        assert!(resolve(&paths, &g, Some(common)).is_err());
        assert!(resolve(&paths, &g, Some("nope")).is_err());
        assert_eq!(resolve(&paths, &g, None).unwrap().id, b.id);
        fs::remove_dir_all(paths.data.parent().unwrap()).unwrap();
    }
}
