use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::OptionalExtension;
use tauri::{AppHandle, Emitter, Manager};
use sysinfo::{Pid, ProcessesToUpdate, System};

use crate::game::achievements;
use crate::models::{Game, RunningGame};
use crate::AppState;

#[derive(Debug, Clone)]
pub struct ActiveSession {
    pub session_id: i64,
    pub pid: u32,
    pub started_at: String,
}

pub type ActiveMap = Arc<Mutex<HashMap<i64, ActiveSession>>>;

pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[target]), true);
    sys.process(target).is_some()
}

pub fn kill_pid(pid: u32) -> bool {
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[target]), true);
    match sys.process(target) {
        Some(p) => p.kill(),
        None => false,
    }
}

/// Sessions started without a known pid (via `steam://`, Epic or a launcher) stay alive while
/// a process runs from one of the game folders, or during the boot grace period.
const LAUNCH_GRACE_SECS: i64 = 90;

/// Lowercases a path and unifies separators so `C:\Games\Foo`, `c:/games/foo`
/// and mixed input compare equal. Returns `None` for empty paths and for
/// filesystem roots — a base of `C:\` would match (or kill) every process on
/// the drive.
fn normalize_path(path: &str) -> Option<String> {
    let lowered = path.trim().to_lowercase();
    if lowered.is_empty() {
        return None;
    }
    let unified: String = lowered
        .chars()
        .map(|c| match c {
            '/' | '\\' => std::path::MAIN_SEPARATOR,
            c => c,
        })
        .collect();
    let trimmed = unified.trim_end_matches(std::path::MAIN_SEPARATOR);
    if trimmed.is_empty() || (trimmed.len() == 2 && trimmed.ends_with(':')) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Folder that contains `path` (treated as a file), as stored in the database.
/// `None` for drive roots, so `C:\Launcher.exe` never becomes "watch the whole drive".
pub fn parent_folder(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parent = std::path::Path::new(trimmed).parent()?;
    let raw = parent.to_string_lossy();
    let cleaned = raw.trim().trim_end_matches(['/', '\\']);
    if cleaned.is_empty() || (cleaned.len() == 2 && cleaned.ends_with(':')) {
        return None;
    }
    Some(cleaned.to_string())
}

/// True when `exe` is the folder itself or lives inside it.
/// Requires a separator boundary so `D:\Games\Silver` does not match
/// `D:\Games\Silver Plaace\game.exe`.
fn exe_under(exe: &std::path::Path, base: &str) -> bool {
    let Some(exe) = normalize_path(&exe.to_string_lossy()) else {
        return false;
    };
    if exe == base {
        return true;
    }
    exe.strip_prefix(base)
        .map(|rest| rest.starts_with(std::path::MAIN_SEPARATOR))
        .unwrap_or(false)
}

/// Executable of a process. Falls back to the command line when the image path
/// is not readable (protected / elevated processes).
fn process_exe(process: &sysinfo::Process) -> Option<std::path::PathBuf> {
    if let Some(exe) = process.exe() {
        return Some(exe.to_path_buf());
    }
    let first = process
        .cmd()
        .iter()
        .map(|arg| arg.to_string_lossy().trim().to_string())
        .find(|arg| !arg.is_empty())?;
    let path = std::path::PathBuf::from(first.trim_matches('"'));
    path.is_absolute().then_some(path)
}

/// True when some running process was started from any of `bases`.
fn any_process_under(bases: &[String]) -> bool {
    if bases.is_empty() {
        return false;
    }
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.processes().values().any(|process| {
        process_exe(process)
            .map(|exe| bases.iter().any(|base| exe_under(&exe, base)))
            .unwrap_or(false)
    })
}

/// Kills every running process that was started from `install_path`.
pub fn kill_by_path(install_path: &str) -> bool {
    let Some(base) = normalize_path(install_path) else {
        return false;
    };
    let own = Pid::from_u32(std::process::id());
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut killed = false;
    for process in sys.processes().values() {
        if process.pid() == own {
            continue;
        }
        if process_exe(process)
            .map(|exe| exe_under(&exe, &base))
            .unwrap_or(false)
            && process.kill()
        {
            killed = true;
        }
    }
    killed
}

/// Every folder that belongs to the game: its install folder, the folder holding
/// the launcher and the folder holding the game executable.
///
/// Launcher games are matched by folder on purpose — the launcher usually exits
/// as soon as the real game process is up, and both sit side by side in the
/// game folder. Any process started from one of these folders counts as
/// "the game is running".
pub fn game_folders(game: &Game) -> Vec<String> {
    folders_from(
        game.install_path.as_deref(),
        game.launcher_path.as_deref(),
        game.executable_path.as_deref(),
    )
}

fn folders_from(
    install_path: Option<&str>,
    launcher_path: Option<&str>,
    executable_path: Option<&str>,
) -> Vec<String> {
    let mut folders: Vec<String> = Vec::new();
    let mut push = |raw: Option<String>| {
        if let Some(folder) = raw.as_deref().and_then(normalize_path) {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
    };

    push(install_path.map(str::to_string));
    push(launcher_path.and_then(parent_folder));
    push(executable_path.and_then(parent_folder));
    folders
}

fn grace_active(started_at: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(started_at)
        .map(|started| {
            (Utc::now() - started.with_timezone(&Utc)).num_seconds() < LAUNCH_GRACE_SECS
        })
        .unwrap_or(false)
}

/// Whether an active session should still be considered running.
pub fn session_alive(state: &AppState, game_id: i64, session: &ActiveSession) -> bool {
    if session.pid != 0 && pid_alive(session.pid) {
        return true;
    }
    let Ok(game) = crate::commands::games::get_game_internal(state, game_id) else {
        return false;
    };
    // Any process started from a game folder keeps the session alive. This is what
    // covers launcher-based launches: the launcher (and then the game) runs from
    // its own folder and may exit or restart at any moment, so the folder — not a
    // single pid — is the reliable signal.
    if any_process_under(&game_folders(&game)) {
        return true;
    }
    // The process we spawned is gone and nothing runs from the game folders.
    if session.pid != 0 {
        return false;
    }
    // Steam may still be downloading or booting the game.
    grace_active(&session.started_at)
}

/// Reconciles sessions that were left open when the app was closed.
pub fn recover_sessions(app: &AppHandle) {
    let state = app.state::<AppState>();
    let open: Vec<(i64, i64, String, Option<i64>)> = match state.db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, game_id, started_at, pid FROM game_sessions WHERE ended_at IS NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }) {
        Ok(v) => v,
        Err(e) => {
            log::error!("recover_sessions: {e}");
            return;
        }
    };

    for (session_id, game_id, started_at, pid) in open {
        let candidate = ActiveSession {
            session_id,
            pid: pid.unwrap_or(0) as u32,
            started_at: started_at.clone(),
        };
        let alive = session_alive(&state, game_id, &candidate);
        if alive {
            if let Ok(mut active) = state.active.lock() {
                active.insert(game_id, candidate);
            }
            log::info!("Recovered running session for game {game_id} (pid {pid:?})");
            let _ = app.emit(
                "game-started",
                serde_json::json!({ "gameId": game_id, "recovered": true }),
            );
        } else {
            // Process died while we were not running — close the session.
            let started = DateTime::parse_from_rfc3339(&started_at)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            let duration = (Utc::now() - started).num_seconds().max(0);
            let res = state.db.with(|conn| {
                conn.execute(
                    "UPDATE game_sessions SET ended_at = ?1, duration_seconds = ?2 WHERE id = ?3 AND ended_at IS NULL",
                    rusqlite::params![Utc::now().to_rfc3339(), duration, session_id],
                )?;
                conn.execute(
                    "UPDATE games SET total_playtime_seconds = total_playtime_seconds + ?1 WHERE id = ?2",
                    rusqlite::params![duration, game_id],
                )?;
                Ok(())
            });
            if let Err(e) = res {
                log::error!("Failed to close orphan session {session_id}: {e}");
            } else {
                log::info!("Closed orphan session {session_id} ({duration}s)");
                let _ = app.emit("game-stopped", serde_json::json!({ "gameId": game_id }));
                achievements::evaluate(app);
            }
        }
    }
}

/// Finalizes an active session: writes duration, updates playtime, emits events.
pub fn finish_session(app: &AppHandle, game_id: i64) -> Result<i64, crate::error::AppError> {
    let state = app.state::<AppState>();
    let active_session = state
        .active
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&game_id));

    let (session_id, started_at) = match active_session {
        Some(a) => (a.session_id, a.started_at),
        None => {
            // No in-memory session; try to close the newest open row.
            let row = state.db.with(|conn| {
                conn.query_row(
                    "SELECT id, started_at FROM game_sessions WHERE game_id = ?1 AND ended_at IS NULL ORDER BY id DESC LIMIT 1",
                    [game_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .map_err(|_| crate::error::AppError::NotFound("active session".into()))
            });
            match row {
                Ok(v) => v,
                Err(_) => return Ok(0),
            }
        }
    };

    let started = DateTime::parse_from_rfc3339(&started_at)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let duration = (Utc::now() - started).num_seconds().max(1);
    let now = Utc::now().to_rfc3339();

    state.db.with(|conn| {
        let updated = conn.execute(
            "UPDATE game_sessions SET ended_at = ?1, duration_seconds = ?2 WHERE id = ?3 AND ended_at IS NULL",
            rusqlite::params![now, duration, session_id],
        )?;
        if updated == 0 {
            // Another path already closed this session — do not double-count playtime.
            return Ok(());
        }
        conn.execute(
            "UPDATE games SET total_playtime_seconds = total_playtime_seconds + ?1, last_played_at = ?2 WHERE id = ?3",
            rusqlite::params![duration, now, game_id],
        )?;
        Ok(())
    })?;

    log::info!(
        "Session {} finished for game {}: {}s",
        session_id,
        game_id,
        duration
    );

    let _ = app.emit(
        "game-stopped",
        serde_json::json!({ "gameId": game_id, "durationSeconds": duration }),
    );
    let _ = app.emit("statistics-updated", serde_json::json!({}));
    achievements::evaluate(app);

    Ok(duration)
}

/// Background monitoring loop: checks active pids every `interval_secs`.
pub fn start_monitor(app: AppHandle) {
    std::thread::spawn(move || loop {
        let interval = monitoring_interval(&app);
        std::thread::sleep(Duration::from_secs(interval));

        let active_map = app.state::<AppState>().active.clone();
        let snapshot: Vec<(i64, ActiveSession)> = match active_map.lock() {
            Ok(map) => map.iter().map(|(k, v)| (*k, v.clone())).collect(),
            Err(_) => Vec::new(),
        };

        let state = app.state::<AppState>();
        for (game_id, session) in snapshot {
            if !session_alive(&state, game_id, &session) {
                log::info!("Game {game_id} is no longer running (pid {})", session.pid);
                if let Err(e) = finish_session(&app, game_id) {
                    log::error!("Failed to finish session for game {game_id}: {e}");
                }
            }
        }

        update_tray_session_text(&app);
    });
}

fn monitoring_interval(app: &AppHandle) -> u64 {
    let state = app.state::<AppState>();
    let raw: Option<String> = state
        .db
        .with(|conn| {
            conn.query_row(
                "SELECT value FROM settings WHERE key = 'monitoring_interval'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(crate::error::AppError::Database)
        })
        .unwrap_or(None);
    raw.and_then(|v| v.parse::<u64>().ok()).unwrap_or(2).clamp(1, 10)
}

fn update_tray_session_text(app: &AppHandle) {
    let state = app.state::<AppState>();
    let running = running_games(app);
    let text = running
        .first()
        .map(|g| {
            let active = state.active.lock().ok().and_then(|m| m.get(&g.game_id).cloned());
            let elapsed = active
                .map(|a| {
                    DateTime::parse_from_rfc3339(&a.started_at)
                        .map(|s| (Utc::now() - s.with_timezone(&Utc)).num_seconds().max(0))
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            format!("{} — {}", g.title, crate::game::format_hms(elapsed))
        })
        .unwrap_or_else(|| "Нет активной сессии".into());

    if let Ok(guard) = state.tray_session_item.lock() {
        if let Some(item) = guard.as_ref() {
            let _ = item.set_text(text);
        }
    }

    let tooltip = running
        .first()
        .map(|g| format!("Game Space — В игре: {}", g.title))
        .unwrap_or_else(|| "Game Space".into());
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

pub fn running_games(app: &AppHandle) -> Vec<RunningGame> {
    let state = app.state::<AppState>();
    let active: Vec<(i64, ActiveSession)> = match state.active.lock() {
        Ok(map) => map.iter().map(|(k, v)| (*k, v.clone())).collect(),
        Err(_) => return Vec::new(),
    };

    let mut out = Vec::new();
    for (game_id, session) in active {
        if !session_alive(&state, game_id, &session) {
            continue;
        }
        if let Ok(game) = crate::commands::games::get_game_internal(&state, game_id) {
            out.push(RunningGame {
                game_id,
                title: game.title,
                pid: session.pid as i64,
                started_at: session.started_at,
                cover_path: game.cover_path,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn normalize_path_unifies_case_and_separators() {
        let expected = format!(
            "d:{}games{}foo",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        );
        assert_eq!(normalize_path("D:/Games/Foo/").as_deref(), Some(expected.as_str()));
        assert_eq!(
            normalize_path("  D:\\Games\\Foo  ").as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn normalize_path_rejects_roots_and_empty_input() {
        assert_eq!(normalize_path("C:\\"), None);
        assert_eq!(normalize_path("/"), None);
        assert_eq!(normalize_path("   "), None);
    }

    #[test]
    fn parent_folder_returns_the_game_root() {
        let launcher = Path::new("D:")
            .join("Games")
            .join("Silver Plaace")
            .join("launcher.exe");
        let root = Path::new("D:").join("Games").join("Silver Plaace");
        assert_eq!(
            parent_folder(&launcher.to_string_lossy()).as_deref(),
            Some(root.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn parent_folder_never_returns_a_drive_root() {
        let launcher = Path::new("D:").join("launcher.exe");
        assert_eq!(parent_folder(&launcher.to_string_lossy()), None);
        assert_eq!(parent_folder("   "), None);
        assert_eq!(parent_folder(""), None);
    }

    #[test]
    fn exe_under_requires_a_folder_boundary() {
        let base = normalize_path("D:\\Games\\Silver").unwrap();
        assert!(exe_under(&Path::new("D:\\Games\\Silver").join("game.exe"), &base));
        assert!(exe_under(Path::new("D:/Games/Silver"), &base));
        // A sibling game whose name starts with the same word must not match.
        assert!(!exe_under(
            &Path::new("D:\\Games\\Silver Plaace").join("game.exe"),
            &base
        ));
        assert!(!exe_under(
            &Path::new("D:\\Games\\Other").join("game.exe"),
            &base
        ));
    }

    #[test]
    fn game_folders_cover_the_launcher_folder() {
        let launcher = Path::new("D:")
            .join("Games")
            .join("Silver Plaace")
            .join("launcher.exe")
            .to_string_lossy()
            .into_owned();
        let root = Path::new("D:").join("Games").join("Silver Plaace");
        let expected = normalize_path(&root.to_string_lossy()).unwrap();

        // No install path stored yet — the launcher's own folder is enough.
        assert_eq!(folders_from(None, Some(&launcher), None), vec![expected.clone()]);
        // A stored install path and the launcher folder deduplicate into one.
        assert_eq!(
            folders_from(Some(&root.to_string_lossy()), Some(&launcher), None),
            vec![expected]
        );
    }

    #[test]
    fn game_folders_ignore_paths_outside_any_folder() {
        assert!(folders_from(None, None, None).is_empty());
        assert!(folders_from(Some("D:\\"), None, None).is_empty());
    }
}
