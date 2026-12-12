use super::*;

/// What a team member's preamble writes where today's date goes. A model
/// asked for "today" makes one up (AGE-808: an ADR came back dated
/// 2026-07-24), so [`load_team`] replaces the token with the local date,
/// `YYYY-MM-DD`, before anyone sees the preamble.
pub const TODAY_TOKEN: &str = "{{today}}";

/// Replace every [`TODAY_TOKEN`] in `spec`'s preamble with `today`.
pub fn fill_today(spec: &mut AgentSpec, today: chrono::NaiveDate) {
    if let Some(preamble) = spec.agent.preamble.as_mut()
        && preamble.contains(TODAY_TOKEN)
    {
        *preamble = preamble.replace(TODAY_TOKEN, &today.format("%Y-%m-%d").to_string());
    }
}

/// What a video team member's preamble writes where the film engine's command
/// goes. [`load_team`] installs the engine, a Python script compiled into
/// Chatty with the Inter font it draws with, under the data directory and
/// replaces the token with the command that runs it.
pub const FILM_ENGINE_TOKEN: &str = "{{film_engine}}";

pub(super) const FILM_ENGINE: &str = include_str!("../../../assets/film/chatty-film");
const FILM_FILES: [(&str, &[u8]); 3] = [
    (
        "fonts/Inter-Black.otf",
        include_bytes!("../../../assets/film/fonts/Inter-Black.otf"),
    ),
    (
        "fonts/Inter-Bold.otf",
        include_bytes!("../../../assets/film/fonts/Inter-Bold.otf"),
    ),
    (
        "fonts/OFL.txt",
        include_bytes!("../../../assets/film/fonts/OFL.txt"),
    ),
];

/// Write the film engine and its fonts to `<data_dir>/chatty/tools/film/`
/// (a temporary directory when there is no data directory), rewriting a
/// file only when its contents changed, and return the script's path.
pub fn install_film_engine(data_dir: Option<&Path>) -> Result<PathBuf> {
    let base = data_dir.map_or_else(
        || std::env::temp_dir().join("chatty-film-engine"),
        Path::to_path_buf,
    );
    let dir = base.join("chatty").join("tools").join("film");
    let write = |path: &Path, bytes: &[u8]| -> Result<()> {
        if std::fs::read(path).ok().as_deref() != Some(bytes) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(())
    };
    let script = dir.join("chatty-film");
    write(&script, FILM_ENGINE.as_bytes())?;
    for (name, bytes) in FILM_FILES {
        write(&dir.join(name), bytes)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("making {} executable", script.display()))?;
    }
    Ok(script)
}

/// The command that runs the film engine at `script` with Python 3.
pub fn film_engine_command(script: &Path) -> String {
    if cfg!(windows) {
        format!("py -3 \"{}\"", script.display())
    } else {
        format!("python3 \"{}\"", script.display())
    }
}

/// Replace every [`FILM_ENGINE_TOKEN`] in `spec`'s preamble with the command
/// that runs the film engine, installing it first. A spec without the token
/// is left alone and installs nothing.
pub fn fill_film_engine(spec: &mut AgentSpec, data_dir: Option<&Path>) {
    let Some(preamble) = spec.agent.preamble.as_mut() else {
        return;
    };
    if !preamble.contains(FILM_ENGINE_TOKEN) {
        return;
    }
    let command = match install_film_engine(data_dir) {
        Ok(script) => film_engine_command(&script),
        Err(err) => {
            tracing::warn!("the film engine could not be installed: {err:#}");
            format!("(not available: the film engine could not be installed: {err:#})")
        }
    };
    *preamble = preamble.replace(FILM_ENGINE_TOKEN, &command);
}

/// `spec` with [`TODAY_TOKEN`] and [`FILM_ENGINE_TOKEN`] replaced in its
/// preamble: the same words [`load_team`] gives a team member, for a spec run
/// without a team (the desktop's `/agent <leader>`). A spec with neither token
/// is returned as it is and installs nothing.
pub fn with_tokens_filled(spec: &AgentSpec, data_dir: Option<&Path>) -> AgentSpec {
    let has_token = spec
        .agent
        .preamble
        .as_deref()
        .is_some_and(|text| text.contains(TODAY_TOKEN) || text.contains(FILM_ENGINE_TOKEN));
    if !has_token {
        return spec.clone();
    }
    let mut filled = spec.clone();
    fill_today(&mut filled, chrono::Local::now().date_naive());
    fill_film_engine(&mut filled, data_dir);
    filled
}
