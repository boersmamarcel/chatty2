//! `--self-check`: does this binary hold every tool, and do its libraries load?
//!
//! `cargo check` on another operating system says the code compiles there. It
//! does not say that pdfium binds, that the bundled DuckDB opens, or that a
//! tool is still registered in the binary that was built. This module runs
//! those few things for real, without a window, a model or a network, so a
//! release runner can do it on Linux, macOS and Windows (AGE-2567).
//!
//! The caller owns the process setup: it points the profile at a temporary
//! directory and picks the file secret store before calling [`run`], because
//! the first step initializes the repositories.

use std::path::Path;
use std::time::Duration;

use super::tool_surface::{self, ToolSurface};

/// One thing the self-check did, and how it went.
#[derive(Debug, Clone)]
pub struct Step {
    pub name: &'static str,
    /// What was found (`Ok`), or why it failed (`Err`).
    pub outcome: Result<String, String>,
}

/// Everything [`run`] found.
#[derive(Debug, Clone)]
pub struct Report {
    pub steps: Vec<Step>,
    /// The tools this binary offers a model, when the agent could be built.
    pub surface: Option<ToolSurface>,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.steps.iter().all(|step| step.outcome.is_ok())
    }
}

fn step(name: &'static str, outcome: anyhow::Result<String>) -> Step {
    Step {
        name,
        outcome: outcome.map_err(|error| format!("{error:#}")),
    }
}

/// Run every check this build has. `workspace` is an empty directory the
/// agent is built against. Never panics on a failed check: a failure is a
/// step with an `Err`, so the caller can print all of them.
pub async fn run(workspace: &Path) -> Report {
    let mut steps = Vec::new();

    // A bounded keychain probe: nobody is there to answer a prompt.
    let repositories = crate::init_repositories_with(Some(Duration::from_secs(5)));
    let ready = repositories.is_ok();
    steps.push(step(
        "repositories",
        repositories.map(|()| "initialized".to_string()),
    ));

    let mut surface = None;
    if ready {
        match tool_surface::build(workspace).await {
            Ok(built) => {
                steps.push(step(
                    "tools",
                    Ok(format!("{} tools, {}", built.tools.len(), built.key)),
                ));
                surface = Some(built);
            }
            Err(error) => steps.push(step("tools", Err(error))),
        }
    } else {
        steps.push(step(
            "tools",
            Err(anyhow::anyhow!(
                "skipped: the repositories did not initialize"
            )),
        ));
    }

    #[cfg(feature = "pdf")]
    steps.push(step(
        "pdfium",
        super::pdfium_utils::create_pdfium().map(|_handle| "library bound".to_string()),
    ));

    #[cfg(feature = "duckdb")]
    steps.push(step("duckdb", duckdb_answers()));

    #[cfg(feature = "math-render")]
    steps.push(step(
        "formula",
        super::math_renderer_service::MathRendererService::new()
            .render_to_svg(r"\frac{a}{b}", false)
            .map(|svg| format!("rendered, {} bytes of SVG", svg.len())),
    ));

    #[cfg(feature = "mermaid")]
    steps.push(step(
        "mermaid",
        super::mermaid_renderer_service::MermaidRendererService::new()
            .render_to_svg("flowchart LR\n    A --> B", false)
            .map(|svg| format!("rendered, {} bytes of SVG", svg.len())),
    ));

    Report { steps, surface }
}

/// The bundled DuckDB opens in memory and computes.
#[cfg(feature = "duckdb")]
fn duckdb_answers() -> anyhow::Result<String> {
    let connection = duckdb::Connection::open_in_memory()?;
    let answer: i64 = connection.query_row("SELECT 6 * 7", [], |row| row.get(0))?;
    anyhow::ensure!(answer == 42, "SELECT 6 * 7 returned {answer}");
    Ok("in-memory database answered".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every check this build has passes on a machine that can run the tests,
    /// and the report carries the tools the agent offers.
    #[tokio::test]
    async fn every_check_passes_and_the_tools_are_reported() {
        let workspace = tempfile::tempdir().expect("a scratch workspace");
        let report = run(workspace.path()).await;

        for step in &report.steps {
            assert!(step.outcome.is_ok(), "{}: {:?}", step.name, step.outcome);
        }
        assert!(report.passed());
        let names: Vec<&str> = report.steps.iter().map(|step| step.name).collect();
        assert_eq!(&names[..2], ["repositories", "tools"]);
        let surface = report.surface.expect("the agent was built");
        assert!(surface.tools.iter().any(|tool| tool == "read_file"));
        assert_eq!(surface.sha256.len(), 64);
    }

    /// A failed step fails the report and keeps its reason.
    #[test]
    fn a_failed_step_fails_the_report() {
        let report = Report {
            steps: vec![
                step("repositories", Ok("initialized".to_string())),
                step("pdfium", Err(anyhow::anyhow!("library not found"))),
            ],
            surface: None,
        };
        assert!(!report.passed());
        assert_eq!(
            report.steps[1].outcome.as_ref().unwrap_err(),
            "library not found"
        );
    }
}
