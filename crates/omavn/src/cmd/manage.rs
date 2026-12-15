use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use omavn_core::library::{self, Display, Game};
use omavn_core::{Paths, launch, runtime, snapshot};

use super::{ago, exit_code, open_url, pick_in_terminal};
use crate::cli::{ExecArgs, MetaArgs, RemoveArgs, SavesArgs, SetArgs, WinetricksArgs};
use crate::ui::Ui;
use omavn_core::paths::pretty;

pub fn meta(paths: &Paths, ui: &Ui, args: MetaArgs) -> Result<ExitCode> {
    let MetaArgs { game, vndb, all } = args;
    let mut games = if all {
        library::list(paths)?
    } else {
        let q = game.context("which game? (or --all)")?;
        vec![library::find(paths, &q)?]
    };
    for g in &mut games {
        (ui as &dyn omavn_core::Reporter).step(g.title.clone());
        omavn_core::meta::refresh(paths, g, vndb.as_deref(), vndb.is_some(), ui)?;
    }
    ui.finish_progress();
    ui.result(&games, || {
        ui.success(&format!("refreshed {} game(s)", games.len()))
    });
    Ok(ExitCode::SUCCESS)
}

pub fn set(paths: &Paths, ui: &Ui, args: SetArgs) -> Result<ExitCode> {
    let SetArgs { game, key, value } = args;
    let mut game = library::find(paths, &game)?;
    apply_setting(&mut game, &key, value.as_deref())?;
    game.save(paths)?;
    ui.result(&game, || ui.success(&format!("{}: {key} updated", game.id)));
    Ok(ExitCode::SUCCESS)
}

pub fn remove(paths: &Paths, ui: &Ui, args: RemoveArgs) -> Result<ExitCode> {
    let RemoveArgs { game, pick, yes } = args;
    let game = match game {
        Some(g) => library::find(paths, &g)?,
        None if pick => match pick_game(paths)? {
            Some(g) => g,
            None => return Ok(ExitCode::SUCCESS),
        },
        None => match pick_in_terminal(paths, "Remove")? {
            Some(g) => g,
            None => return Ok(ExitCode::SUCCESS),
        },
    };
    let dir = game.dir(paths);
    if !yes && !ui.confirm(&format!("delete {} ({})?", game.title, dir.display()))? {
        bail!("cancelled (pass --yes to skip this prompt)");
    }
    // The saves go with the game folder; keep a copy that outlives it.
    let kept = snapshot::take(paths, &game, snapshot::Reason::Remove, false)
        .with_context(|| format!("snapshotting {}'s saves (nothing was removed)", game.id))?;
    omavn_core::meta::remove(paths, &game);
    std::fs::remove_dir_all(&dir)?;
    let report = serde_json::json!({
        "removed": game.id,
        "saves_snapshot": kept.as_ref().map(|s| &s.path),
    });
    ui.result(&report, || {
        ui.success(&format!("removed {}", game.id));
        if let Some(s) = &kept {
            ui.line(&ui.dim(&format!(
                "  saves kept in {}; after reinstalling: omavn saves {} --restore",
                pretty(&s.path),
                game.id
            )));
        }
    });
    Ok(ExitCode::SUCCESS)
}

pub fn exec(paths: &Paths, ui: &Ui, args: ExecArgs) -> Result<ExitCode> {
    let ExecArgs { game, command } = args;
    let game = library::find(paths, &game)?;
    let files = game.files_dir(paths);
    let spec = launch::proton_spec(
        paths,
        &game.prefix(paths),
        &game.umu_id(),
        command,
        files,
        ui,
    )?;
    ui.finish_progress();
    let status = spec.command().status()?;
    Ok(exit_code(status))
}

pub fn winetricks(paths: &Paths, ui: &Ui, args: WinetricksArgs) -> Result<ExitCode> {
    let WinetricksArgs { game, verbs } = args;
    let mut game = library::find(paths, &game)?;
    if game.runner != library::Runner::Proton {
        bail!(
            "{} runs natively; winetricks only applies to Proton games",
            game.title
        );
    }
    (ui as &dyn omavn_core::Reporter).step(format!("winetricks {}", verbs.join(" ")));
    launch::winetricks(paths, &game, &verbs, ui)?;
    for v in verbs {
        if !game.winetricks.contains(&v) {
            game.winetricks.push(v);
        }
    }
    game.save(paths)?;
    ui.result(&game.winetricks, || {
        ui.success(&format!("installed into {}", game.id))
    });
    Ok(ExitCode::SUCCESS)
}

pub fn saves(paths: &Paths, ui: &Ui, args: SavesArgs) -> Result<ExitCode> {
    let SavesArgs {
        game,
        open,
        import,
        dry_run,
        backup,
        history,
        restore,
    } = args;
    let game = game.map(|g| library::find(paths, &g)).transpose()?;
    if backup || history || restore.is_some() {
        let Some(game) = game else {
            bail!("which game?")
        };
        return snapshots(paths, ui, &game, backup, restore);
    }
    if let Some(src) = import {
        // A single save folder for a named game: copy it as-is.
        if let Some(g) = &game
            && !looks_like_windows(&src)
        {
            let dest = omavn_core::saves::import(paths, g, &src)?;
            ui.result(&serde_json::json!({ "imported": dest }), || {
                ui.success(&format!("copied saves to {}", pretty(&dest)))
            });
            return Ok(ExitCode::SUCCESS);
        }
        let games = match game {
            Some(g) => vec![g],
            None => library::list(paths)?,
        };
        return import_from_windows(paths, ui, &games, &src, dry_run);
    }
    let Some(game) = game else {
        bail!("which game?")
    };
    let dirs = omavn_core::saves::find(paths, &game);
    if open && let Some(d) = dirs.first() {
        open_url(&d.display().to_string());
    }
    ui.result(&dirs, || {
        if dirs.is_empty() {
            ui.line("no saves found yet (play a bit, then check again)");
        }
        for d in &dirs {
            ui.line(&pretty(d));
        }
    });
    Ok(ExitCode::SUCCESS)
}

fn snapshots(
    paths: &Paths,
    ui: &Ui,
    game: &Game,
    backup: bool,
    restore: Option<String>,
) -> Result<ExitCode> {
    if backup {
        let Some(snap) = snapshot::take(paths, game, snapshot::Reason::Manual, false)? else {
            bail!(
                "no saves found for {} yet (play a bit, or see `omavn saves {}`)",
                game.title,
                game.id
            );
        };
        ui.result(&snap, || {
            ui.success(&format!(
                "saved {} ({} files, {})",
                snap.id,
                snap.files,
                size(snap.bytes)
            ));
            ui.line(&ui.dim(&format!("  {}", pretty(&snap.path))));
        });
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(query) = restore {
        let query = Some(query.as_str()).filter(|q| !q.is_empty());
        let snap = snapshot::resolve(paths, game, query)?;
        let done = snapshot::restore(paths, game, &snap)?;
        ui.result(&done, || {
            ui.success(&format!(
                "restored {} ({} files) for {}",
                done.snapshot, done.files, game.title
            ));
            for f in &done.folders {
                ui.line(&ui.dim(&format!("  {}", pretty(f))));
            }
            if let Some(prev) = &done.previous {
                ui.line(&ui.dim(&format!("  undo: omavn saves {} --restore {prev}", game.id)));
            }
        });
        return Ok(ExitCode::SUCCESS);
    }
    let snaps = snapshot::list(paths, &game.id)?;
    ui.result(&snaps, || {
        if snaps.is_empty() {
            ui.line(&format!(
                "no snapshots yet. omavn takes one before each session; or now: omavn saves {} --backup",
                game.id
            ));
        }
        let w = snaps.iter().map(|s| s.id.len()).max().unwrap_or(0);
        for s in &snaps {
            let when = ago(s.taken_at);
            ui.line(&format!(
                "{:<w$}  {:<8} {:>9}  {}",
                s.id,
                s.reason.name(),
                size(s.bytes),
                ui.dim(&format!("{} files, {when}", s.files))
            ));
        }
    });
    Ok(ExitCode::SUCCESS)
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

/// A drive, a `Users` folder, or a user profile (rather than one game's
/// save folder).
fn looks_like_windows(p: &std::path::Path) -> bool {
    let has = |name: &str| {
        std::fs::read_dir(p).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        })
    };
    has("Users")
        || has("AppData")
        || has("Documents")
        || p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("users"))
}

fn import_from_windows(
    paths: &Paths,
    ui: &Ui,
    games: &[Game],
    src: &std::path::Path,
    dry_run: bool,
) -> Result<ExitCode> {
    let found = omavn_core::migrate::scan(paths, games, src)?;
    let mut copied = Vec::new();
    if !dry_run {
        for f in &found {
            let g = games
                .iter()
                .find(|g| g.id == f.game)
                .expect("scan only returns given games");
            let backup = omavn_core::migrate::copy(paths, g, f)?;
            copied.push(
                serde_json::json!({ "game": f.game, "from": f.from, "to": f.to, "backup": backup }),
            );
        }
    }
    let missing: Vec<&Game> = games
        .iter()
        .filter(|g| !found.iter().any(|f| f.game == g.id))
        .collect();
    let report = serde_json::json!({ "found": found, "copied": copied, "dry_run": dry_run });
    ui.result(&report, || {
        for f in &found {
            let verb = if dry_run { "would copy" } else { "copied" };
            ui.success(&format!("{}: {verb} {} files", f.game, f.files));
            ui.line(&ui.dim(&format!("    from {}  ({})", f.from.display(), f.why)));
            ui.line(&ui.dim(&format!("    to   {}", pretty(&f.to))));
        }
        if !missing.is_empty() {
            let ids: Vec<&str> = missing.iter().map(|g| g.id.as_str()).collect();
            ui.line(&format!("no saves found for: {}", ids.join(", ")));
            ui.line(&ui.dim(
                "  if you know where one keeps them: omavn saves <game> --import <that folder>",
            ));
        }
    });
    Ok(ExitCode::SUCCESS)
}

fn pick_game(paths: &Paths) -> Result<Option<Game>> {
    let games = library::list(paths)?;
    if runtime::which("omarchy-menu-select").is_none() {
        bail!("pass the game to remove");
    }
    let rows: Vec<String> = games
        .iter()
        .map(|g| format!("󰂺\t{}\t{}", g.title, g.id))
        .collect();
    let out = std::process::Command::new("omarchy-menu-select")
        .arg("Remove visual novel")
        .args(&rows)
        .output()?;
    let sel = String::from_utf8_lossy(&out.stdout);
    let Some(id) = sel.trim().split('\t').nth(1) else {
        return Ok(None);
    };
    Ok(Some(library::load(paths, id)?))
}

fn apply_setting(game: &mut Game, key: &str, value: Option<&str>) -> Result<()> {
    match (key, value) {
        ("display", v) => {
            game.display = match v.unwrap_or("auto") {
                "auto" => Display::Auto,
                "gamescope" => Display::Gamescope,
                "window" => Display::Window,
                other => bail!("display must be auto, gamescope, or window (got `{other}`)"),
            }
        }
        ("target" | "default-target", Some(v)) => {
            game.target(Some(v))?;
            game.default_target = v.to_string();
        }
        ("title", Some(v)) => game.title = v.to_string(),
        // Untranslated Japanese games often need a Japanese locale (Shift-JIS text).
        ("locale", v) => {
            for var in ["LANG", "LC_ALL"] {
                match v {
                    Some(l) => game.env.insert(var.into(), normalize_locale(l)),
                    None => game.env.remove(var),
                };
            }
        }
        (k, v) if k.starts_with("env.") => {
            let name = &k[4..];
            match v {
                Some(v) => game.env.insert(name.to_string(), v.to_string()),
                None => game.env.remove(name),
            };
        }
        (k, None) => bail!("`{k}` needs a value"),
        (k, _) => bail!("unknown setting `{k}` (display, target, title, locale, env.NAME)"),
    }
    Ok(())
}

/// `ja` -> `ja_JP.UTF-8`; full locale names pass through.
fn normalize_locale(l: &str) -> String {
    match l {
        "ja" => omavn_core::install::JAPANESE_LOCALE.into(),
        "zh" | "zh-cn" => "zh_CN.UTF-8".into(),
        "zh-tw" => "zh_TW.UTF-8".into(),
        "ko" => "ko_KR.UTF-8".into(),
        "en" => "en_US.UTF-8".into(),
        other => other.into(),
    }
}
