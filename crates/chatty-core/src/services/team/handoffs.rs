use super::*;

/// Read and compile every schema `file.handoffs` names, from the team's
/// directory or, for a preset, from the schemas compiled in beside it. A
/// role must be on the roster (the leader hands off to nobody), and a
/// schema's `x-must-be-read` may only name roles that have a schema of
/// their own.
pub(super) fn load_handoffs(
    id: &str,
    file: &TeamFile,
    source: &TeamSource,
) -> Result<BTreeMap<String, HandoffContract>> {
    if file.handoffs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut contracts = BTreeMap::new();
    for (role, relative) in &file.handoffs {
        if !file.agents.contains(role) {
            bail!("`handoffs` names '{role}', which is not in `agents`");
        }
        let (path, text) = match source {
            TeamSource::Dir(dir) => {
                let path = dir.join(relative);
                let text = std::fs::read_to_string(&path).with_context(|| {
                    format!("failed to read {role}'s schema {}", path.display())
                })?;
                (path, text)
            }
            TeamSource::Preset => {
                let text = PRESETS
                    .iter()
                    .find(|preset| preset.id == id)
                    .and_then(|preset| {
                        preset
                            .schemas
                            .iter()
                            .find(|(path, _)| *path == relative.as_str())
                    })
                    .map(|(_, text)| text.to_string())
                    .with_context(|| {
                        format!("preset '{id}' does not compile in {role}'s schema {relative}")
                    })?;
                (PathBuf::from(relative), text)
            }
        };
        let schema: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("{role}'s schema {} is not JSON", path.display()))?;
        handoff::compile(&schema).map_err(|e| {
            anyhow::anyhow!(
                "{role}'s schema {} is not a valid JSON Schema: {e}",
                path.display()
            )
        })?;
        for earlier in handoff::read_rules(&schema)
            .map_err(|e| anyhow::anyhow!("{role}'s schema {}: {e}", path.display()))?
            .keys()
        {
            if !file.handoffs.contains_key(earlier) {
                bail!(
                    "{role}'s schema {} must read '{earlier}', which has no handoff schema",
                    path.display()
                );
            }
        }
        contracts.insert(
            role.clone(),
            HandoffContract {
                role: role.clone(),
                schema: chatty_fabric::wire::Opaque::from_value(&schema)
                    .with_context(|| format!("{role}'s schema {}", path.display()))?,
            },
        );
    }
    Ok(contracts)
}
