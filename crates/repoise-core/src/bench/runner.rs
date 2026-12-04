//! Per-trial execution.
//!
//! The coordinator never implements the agent loop. It prepares the trial
//! workspace (worktree, guidance, index — all setup time, outside the timed
//! agent interval), builds the versioned AP-03 adapter request, and
//! delegates the agent process to the protocol host through the checked-in
//! Node bridge: protocol enforcement, usage accounting and child-tree
//! cleanup have one source of truth (the host). The coordinator adds
//! external monotonic timing, cancellation, an outer watchdog, a bounded
//! and cancellable setup interval whose owned child *and descendants* are
//! terminated on the bound or an interrupt (worktree + index, outside the
//! timed agent interval; see `build_trial_index`) and the per-trial record.
//!
//! Trial statuses: host statuses (`completed`, `cancelled`, `agent_error`,
//! `adapter_error`, `budget_stop`, `timeout`, `protocol_error`) pass through
//! unchanged; the coordinator adds `infra_error` (its own setup/spawn
//! failures, including the setup bounds `setup_timeout` /
//! `setup_interrupted` and `interrupted` for a trial whose agent interval
//! never started) and the scheduler adds `not_started` (budget cap,
//! interruption, drift). Every attempt is recorded; nothing is silently
//! retried.

use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::error::Error;

use super::artifacts::{self, Layout};
use super::plan::Trial;
use super::preflight::Preflight;
use super::suite::{Condition, Suite, Task};
use super::workspace::Workspace;

/// Grace between a cooperative cancel and the forced tree kill.
const CANCEL_GRACE: Duration = Duration::from_secs(15);
/// Outer watchdog margin over the host's own wall-clock enforcement.
const OUTER_WATCHDOG_MARGIN: Duration = Duration::from_secs(120);
/// How often the coordinator polls the bridge for cancellation/status.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// File name of a trial's MCP server audit sink (under the trial
/// directory, outside the agent-visible trial workspace).
pub const AUDIT_SINK_FILENAME: &str = "mcp-audit.ndjson";
/// Bound on how much of one trial's audit sink the coordinator reads
/// (per-record bytes are already bounded at the server).
const MAX_AUDIT_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Bound on how much of one setup child's stdout/stderr the coordinator
/// keeps (the tail: the last progress/error lines of a stuck child are the
/// useful diagnostics).
const MAX_SETUP_DIAGNOSTIC_BYTES: u64 = 256 * 1024;
/// Bound on how long the setup pipes are waited on for EOF after the setup
/// child's tree has been terminated. Kept well above a poll interval so a
/// healthy capture is never cut short, and short enough that the setup
/// deadline stays finite when the wait would otherwise hang (see
/// `collect_setup_output`).
const SETUP_DRAIN_GRACE: Duration = Duration::from_secs(5);
/// How often the setup capture is polled inside its drain grace.
const SETUP_DRAIN_POLL: Duration = Duration::from_millis(50);
/// Grace used when the setup child succeeded and its pipes still will not
/// close. The result is already known and the success diagnostic is discarded,
/// so waiting the full `SETUP_DRAIN_GRACE` would only tax the experiment: the
/// truncated tail is reported after this much time instead. A descendant that
/// outlived a *successful* build is contained for this long and never
/// terminated, on every platform (see `kill_setup_tree` for why).
const SETUP_SUCCESS_DRAIN: Duration = Duration::from_millis(750);
/// The `schemaVersion` value of summarized audit documents and mode records.
const AUDIT_SCHEMA_VERSION: u64 = 1;
/// The `source` label of summarized audit documents and mode records.
const AUDIT_SOURCE: &str = "server-side observation";

/// Everything the runner needs, shared by every trial of one experiment.
pub struct RunContext {
    pub self_exe: PathBuf,
    pub layout: Layout,
    pub preflight: Preflight,
    pub suite: Suite,
    pub keep_workspaces: bool,
    /// Resolved adapter environment (may include credentials — process
    /// environment only, never serialized into an artifact).
    pub adapter_env: Vec<(String, String)>,
    pub json: bool,
}

/// One recorded trial; `status` is the coordinator-level status.
pub struct TrialOutcome {
    pub status: String,
    pub reason: Option<String>,
    pub summary: String,
}

/// Setup state of a trial that failed before the agent produced anything.
struct InfraSetup {
    workspace: Option<Workspace>,
    setup: Value,
    guidance: Value,
}

/// Timings captured while a trial is being set up.
struct TrialTimings {
    queue_ms: u128,
    setup_started: Instant,
    started: Instant,
}

impl RunContext {
    /// Runs one trial end to end: workspace setup, adapter run, record,
    /// cleanup. Setup/infrastructure failures are recorded as
    /// `infra_error` trials (the run continues); only unwritable records are
    /// fatal.
    pub fn run_trial(
        &self,
        trial: &Trial,
        queue_ms: u128,
        interrupted: &AtomicBool,
    ) -> Result<TrialOutcome, Error> {
        let started = Instant::now();
        let condition = self
            .suite
            .condition(&trial.condition_id)
            .expect("validated condition id");
        let task = self.suite.task(&trial.task_id).expect("validated task id");
        let trial_dir = self.layout.trial_dir(&trial.trial_id);
        let total =
            self.suite.tasks.len() * self.suite.conditions.len() * self.suite.repeat as usize;

        // --- Setup (outside the timed agent interval) ----------------------
        let setup_started = Instant::now();
        let workspace_path = self.layout.workspace_path(&trial.trial_id);
        let workspace = match Workspace::create(
            &self.preflight.root,
            &workspace_path,
            &self.preflight.revision_sha,
            self.preflight.patch_file.as_deref(),
        ) {
            Ok(workspace) => workspace,
            Err(err) => {
                return self.record_infra(
                    trial,
                    TrialTimings {
                        queue_ms,
                        setup_started,
                        started,
                    },
                    InfraSetup {
                        workspace: None,
                        setup: Value::Null,
                        guidance: Value::Null,
                    },
                    "worktree_create_failed",
                    &err.to_string(),
                );
            }
        };
        let worktree_ms = setup_started.elapsed().as_millis();

        let guidance = match condition.retrieval_mode.as_str() {
            "baseline" => match baseline_guidance(&workspace.path) {
                Ok(value) => value,
                Err(err) => {
                    return self.record_infra(
                        trial,
                        TrialTimings {
                            queue_ms,
                            setup_started,
                            started,
                        },
                        InfraSetup {
                            workspace: Some(workspace),
                            setup: Value::Null,
                            guidance: Value::Null,
                        },
                        "baseline_guidance_conflict",
                        &err.to_string(),
                    );
                }
            },
            _ => repoise_guidance(&workspace.path),
        };

        let mut setup = serde_json::Map::new();
        setup.insert("worktreeMs".into(), Value::from(worktree_ms as u64));
        setup.insert("indexMs".into(), Value::Null);
        setup.insert("indexGeneration".into(), Value::Null);
        setup.insert("indexManifestHash".into(), Value::Null);
        setup.insert("vectors".into(), Value::Null);
        if condition.retrieval_mode == "repoise" {
            match build_trial_index(self, &workspace.path, interrupted) {
                Ok(index) => {
                    setup.insert("indexMs".into(), Value::from(index.elapsed_ms as u64));
                    setup.insert("indexGeneration".into(), Value::from(index.generation_id));
                    setup.insert(
                        "indexManifestHash".into(),
                        Value::from(index.manifest_hash.clone()),
                    );
                    setup.insert("vectors".into(), Value::from(index.vectors_total));
                    // A hybrid/vectors-only condition must actually have a
                    // fully published vector set: `repoise index` exits 0 even
                    // when embeddings fail or stay pending, and the pinned
                    // MCP server degrades to lexical for a vectorless index.
                    // Fail setup instead of counting a lexical run as hybrid.
                    if matches!(
                        condition.search_mode.as_deref(),
                        Some("hybrid") | Some("vectors-only")
                    ) && !index_viable_for_vectors(&index)
                    {
                        return self.record_infra(
                            trial,
                            TrialTimings {
                                queue_ms,
                                setup_started,
                                started,
                            },
                            InfraSetup {
                                workspace: Some(workspace),
                                setup: Value::Object(setup),
                                guidance,
                            },
                            "index_missing_vectors",
                            &format!(
                                "condition '{}' requires published vectors, but the trial \
                                 index published {} vector(s) with {} pending and {} \
                                 failed; the pinned MCP server would silently degrade \
                                 to lexical",
                                condition.search_mode.as_deref().unwrap_or(""),
                                index.vectors_total,
                                index.vectors_pending,
                                index.vectors_failed
                            ),
                        );
                    }
                }
                Err(failure) => {
                    return self.record_infra(
                        trial,
                        TrialTimings {
                            queue_ms,
                            setup_started,
                            started,
                        },
                        InfraSetup {
                            workspace: Some(workspace),
                            setup: Value::Object(setup),
                            guidance,
                        },
                        failure.reason,
                        &failure.detail,
                    );
                }
            }
        }
        let setup_ms = setup_started.elapsed().as_millis();

        // --- The timed agent interval ---------------------------------------
        // Re-check the interrupt before starting agent work: an interrupt
        // during setup records this trial (setup time only, agentMs null)
        // and the agent is never launched; the scheduler then marks the
        // remaining slots not_started, so the report stays interrupted
        // (exit 4) with setup time never charged to the agent interval.
        if interrupted.load(Ordering::SeqCst) {
            return self.record_infra(
                trial,
                TrialTimings {
                    queue_ms,
                    setup_started,
                    started,
                },
                InfraSetup {
                    workspace: Some(workspace),
                    setup: Value::Object(setup),
                    guidance,
                },
                "interrupted",
                "the run was interrupted before the agent interval started; \
                 the agent was never launched and no agent time was charged",
            );
        }
        let request = match build_request(self, trial, condition, task, &workspace) {
            Ok(value) => value,
            Err(err) => {
                return self.record_infra(
                    trial,
                    TrialTimings {
                        queue_ms,
                        setup_started,
                        started,
                    },
                    InfraSetup {
                        workspace: Some(workspace),
                        setup: Value::Object(setup),
                        guidance,
                    },
                    "request_build_failed",
                    &err.to_string(),
                );
            }
        };
        let redacted = redact_request(&request);
        if let Err(err) = artifacts::write_json(&trial_dir.join("request.json"), &redacted) {
            return self.record_infra(
                trial,
                TrialTimings {
                    queue_ms,
                    setup_started,
                    started,
                },
                InfraSetup {
                    workspace: Some(workspace),
                    setup: Value::Object(setup),
                    guidance,
                },
                "request_write_failed",
                &err.to_string(),
            );
        }
        let request_hash = crate::hash::sha256_hex(
            serde_json::to_vec(&redacted).map_err(|err| Error::Json(err.to_string()))?,
        );
        let agent_started = Instant::now();
        // A host failure (spawn, request write, wait) still records the trial
        // as infra_error and removes the workspace, so the run continues and
        // the report is always published.
        let host = match run_host(self, trial, &request, &trial_dir, interrupted) {
            Ok(host) => host,
            Err(err) => {
                return self.record_infra(
                    trial,
                    TrialTimings {
                        queue_ms,
                        setup_started,
                        started,
                    },
                    InfraSetup {
                        workspace: Some(workspace),
                        setup: Value::Object(setup),
                        guidance,
                    },
                    "host_run_failed",
                    &err.to_string(),
                );
            }
        };
        let agent_ms =
            host_elapsed_ms(&host.result).unwrap_or_else(|| agent_started.elapsed().as_millis());

        // --- Server-side MCP observation (opt-in audit sink) ------------------
        // For repoise conditions the coordinator designated a per-trial
        // audit sink in this trial's pinned server argv (see mcp_argv);
        // summarize whatever records the server actually wrote. A missing,
        // truncated or absent sink is recorded as such — never as zero tool
        // use or a pass (see summarize_mcp_audit).
        let server_audit = if condition.retrieval_mode == "repoise" {
            Some(summarize_mcp_audit(&trial_dir.join(AUDIT_SINK_FILENAME)))
        } else {
            None
        };

        // --- Record -----------------------------------------------------------
        let total_ms = started.elapsed().as_millis();
        let record = serde_json::json!({
            "schemaVersion": 1,
            "trialId": trial.trial_id,
            "taskId": trial.task_id,
            "conditionId": trial.condition_id,
            "repetition": trial.repetition,
            "orderedIndex": trial.ordered_index,
            "workspaceRoot": workspace.path.to_string_lossy().into_owned(),
            "snapshotRevision": format!("git:{}", self.preflight.revision_sha),
            "setup": Value::Object(setup),
            "guidance": guidance,
            "requestHash": request_hash,
            "hello": host.result.get("hello").cloned(),
            "adapter": host.result.get("adapter").cloned(),
            "harness": host.result.get("harness").cloned(),
            // The per-trial effective harness version (from the adapter's
            // `harness_version` note) and the suite's expected pin: together
            // they make drift across trials visible in every recorded trial,
            // so pooled statistics can never silently mix versions.
            "harnessPin": self.suite.profile.harness.revision.clone(),
            "harnessVersion": observed_harness_version(&host.result),
            "mode": mode_record(condition, &host.result, server_audit.as_ref()),
            "timings": {
                "queueMs": queue_ms,
                "setupMs": setup_ms,
                "agentMs": agent_ms,
                "totalMs": total_ms
            },
            "status": host.status,
            "reason": host.reason,
            "usage": host.result.get("usage").cloned(),
            // Server-side observation of this trial's Repoise MCP usage
            // (null for baseline conditions; see summarize_mcp_audit).
            "audit": server_audit,
            "adapterDurationMs": host.result.get("adapterDurationMs").cloned(),
            "warnings": host.result.get("warnings").cloned().unwrap_or(Value::Array(vec![])),
            "errors": host.result.get("errors").cloned().unwrap_or(Value::Array(vec![])),
            "artifacts": {
                "requestFile": "request.json",
                "eventsFile": "adapter/events.ndjson",
                "resultFile": "adapter/result.json",
                "stderrLog": "adapter/stderr.log",
                "hostLog": "host.log",
                "mcpAuditFile": AUDIT_SINK_FILENAME,
                "trialFile": "trial.json"
            },
            "completeness": if host.result.is_null() { "partial" } else { "complete" }
        });
        if let Err(err) = artifacts::write_json(&trial_dir.join("trial.json"), &record) {
            // setup/guidance were moved into the record above; the record is
            // only the final artifact missing here.
            return self.record_infra(
                trial,
                TrialTimings {
                    queue_ms,
                    setup_started,
                    started,
                },
                InfraSetup {
                    workspace: Some(workspace),
                    setup: Value::Null,
                    guidance: Value::Null,
                },
                "trial_record_write_failed",
                &err.to_string(),
            );
        }

        // --- Grading (AP-05): independent, data-only, after the agent interval ---
        let grading = match super::grading::grade_and_write(
            task,
            &trial_dir,
            &trial.trial_id,
            &trial.condition_id,
            trial.repetition,
            &host.status,
            host.reason.as_deref(),
        ) {
            Ok(grading) => grading,
            Err(err) => {
                let record = super::grading::evaluator_error_record(
                    &trial.trial_id,
                    &trial.task_id,
                    &trial.condition_id,
                    trial.repetition,
                    task.evaluator
                        .as_ref()
                        .map(|evaluator| evaluator.method.as_str())
                        .unwrap_or("none"),
                    &format!("evaluator failure: {err}"),
                );
                if let Err(write_err) =
                    artifacts::write_json(&trial_dir.join("grading.json"), &record)
                {
                    progress(
                        self.json,
                        &format!(
                            "note: could not write grading record for {}: {write_err}",
                            trial_dir.display()
                        ),
                    );
                }
                super::grading::Grading {
                    status: "evaluator_error".into(),
                    method: "none".into(),
                    reason: Some(err),
                    checks: Vec::new(),
                    answer_present: false,
                }
            }
        };

        // --- Cleanup ------------------------------------------------------------
        if !self.keep_workspaces
            && let Err(err) = workspace.remove()
        {
            progress(
                self.json,
                &format!(
                    "note: could not remove workspace {}: {err}",
                    workspace.path.display()
                ),
            );
        }
        Ok(TrialOutcome {
            status: host.status.clone(),
            reason: host.reason.clone(),
            summary: format!(
                "trial {}/{} {id} ({condition}): {status} {reason} (setup {setup_ms} ms, agent {agent_ms} ms, grading {grading})",
                trial.ordered_index + 1,
                total,
                id = trial.trial_id,
                condition = trial.condition_id,
                status = host.status,
                reason = host.reason.as_deref().unwrap_or(""),
                grading = grading.status
            ),
        })
    }

    /// Records one `infra_error` trial (and cleans its workspace) so the
    /// run can continue; the report still lists the failed attempt.
    fn record_infra(
        &self,
        trial: &Trial,
        timings: TrialTimings,
        state: InfraSetup,
        reason: &str,
        detail: &str,
    ) -> Result<TrialOutcome, Error> {
        let record = serde_json::json!({
            "schemaVersion": 1,
            "trialId": trial.trial_id,
            "taskId": trial.task_id,
            "conditionId": trial.condition_id,
            "repetition": trial.repetition,
            "orderedIndex": trial.ordered_index,
            "workspaceRoot": state
                .workspace
                .as_ref()
                .map(|workspace| workspace.path.to_string_lossy().into_owned()),
            "setup": state.setup,
            "guidance": state.guidance,
            "timings": {
                "queueMs": timings.queue_ms,
                "setupMs": timings.setup_started.elapsed().as_millis(),
                "agentMs": null_value(),
                "totalMs": timings.started.elapsed().as_millis()
            },
            "status": "infra_error",
            "reason": reason,
            "errors": [ detail ],
            "completeness": "partial"
        });
        let trial_dir = self.layout.trial_dir(&trial.trial_id);
        artifacts::write_json(&trial_dir.join("trial.json"), &record)?;
        // An infra_error trial was never a completed answer: its grading
        // record is censored (not graded as a wrong answer), so the report's
        // grading counts stay honest.
        let task = self.suite.task(&trial.task_id).expect("validated task id");
        if let Err(err) = super::grading::grade_and_write(
            task,
            &trial_dir,
            &trial.trial_id,
            &trial.condition_id,
            trial.repetition,
            "infra_error",
            Some(reason),
        ) {
            let record = super::grading::evaluator_error_record(
                &trial.trial_id,
                &trial.task_id,
                &trial.condition_id,
                trial.repetition,
                task.evaluator
                    .as_ref()
                    .map(|evaluator| evaluator.method.as_str())
                    .unwrap_or("none"),
                &format!("evaluator failure: {err}"),
            );
            artifacts::write_json(&trial_dir.join("grading.json"), &record)?;
        }
        if let Some(workspace) = state.workspace
            && !self.keep_workspaces
        {
            let _ = workspace.remove();
        }
        progress(
            self.json,
            &format!(
                "trial {}/{} {}: infra_error {reason}",
                trial.ordered_index + 1,
                self.suite.tasks.len() * self.suite.conditions.len() * self.suite.repeat as usize,
                trial.trial_id
            ),
        );
        Ok(TrialOutcome {
            status: "infra_error".into(),
            reason: Some(reason.to_string()),
            summary: format!("{reason}: {detail}"),
        })
    }
}

fn null_value() -> Value {
    Value::Null
}

/// Increments a u64 counter stored as a JSON value.
fn bump(map: &mut serde_json::Map<String, Value>, key: &str) {
    let count = map.get(key).and_then(Value::as_u64).unwrap_or(0);
    map.insert(key.to_string(), Value::from(count + 1));
}

/// Builds the exact argv for one trial's read-only MCP server. The shape
/// (`mcp [ROOT] --search-mode <MODE> [--committed] [--audit-file <PATH>]`)
/// is accepted by the real CLI parser; the CLI integration test starts a
/// server with this argv. `audit_file`, when present, designates this
/// trial's unique machine audit sink: server-side observation of which
/// tools the trial actually invoked and with what retrieval outcome
/// (never the query or result content).
pub fn mcp_argv(
    exe: &Path,
    root: &Path,
    search_mode: &str,
    committed: bool,
    audit_file: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        exe.to_string_lossy().into_owned(),
        "mcp".into(),
        root.to_string_lossy().into_owned(),
        "--search-mode".into(),
        search_mode.to_string(),
    ];
    if committed {
        argv.push("--committed".into());
    }
    if let Some(path) = audit_file {
        argv.push("--audit-file".into());
        argv.push(path.to_string_lossy().into_owned());
    }
    argv
}

/// Builds the AP-03 adapter request for one trial. The MCP server argv
/// pins the enforced retrieval mode (`--search-mode`) and, for committed
/// snapshots, the immutable snapshot mode; the server is bound to the exact
/// trial worktree root.
fn build_request(
    ctx: &RunContext,
    trial: &Trial,
    condition: &Condition,
    task: &Task,
    workspace: &Workspace,
) -> Result<Value, Error> {
    let (prompt, task_hash) = match &task.prompt {
        Some(prompt) => (prompt.clone(), crate::hash::sha256_hex(prompt.as_bytes())),
        None => {
            let contents = task.resolved_prompt()?;
            let task_hash = crate::hash::sha256_hex(contents.as_bytes());
            (contents, task_hash)
        }
    };

    let (retrieval_mode, mcp) = match condition.retrieval_mode.as_str() {
        "baseline" => ("baseline", Value::Null),
        _ => {
            let mode = condition
                .search_mode
                .as_deref()
                .expect("validated searchMode for repoise conditions");
            // The per-trial audit sink lives in the trial directory
            // (coordinator-owned artifacts), outside the agent-visible
            // trial workspace and the indexed corpus.
            let audit_file = ctx
                .layout
                .trial_dir(&trial.trial_id)
                .join(AUDIT_SINK_FILENAME);
            let argv = mcp_argv(
                &ctx.self_exe,
                &workspace.path,
                mode,
                ctx.preflight.snapshot_kind == "commit",
                Some(&audit_file),
            );
            (
                "repoise",
                serde_json::json!({
                    "serverName": "repoise",
                    "argv": argv,
                    "env": mcp_server_env(
                        &ctx.layout.cache_dir,
                        ctx.preflight.embedding_endpoint_env.as_deref(),
                        ctx.preflight.embedding_api_key_env.as_deref(),
                    )
                }),
            )
        }
    };

    let required_capabilities: Vec<String> = if condition.required_capabilities.is_empty() {
        if retrieval_mode == "repoise" {
            vec![
                "fresh_sessions".to_string(),
                "isolated_state".to_string(),
                "mcp_config".to_string(),
                "usage_semantics".to_string(),
                "cancellation".to_string(),
            ]
        } else {
            vec![
                "fresh_sessions".to_string(),
                "isolated_state".to_string(),
                "usage_semantics".to_string(),
                "cancellation".to_string(),
            ]
        }
    } else {
        condition.required_capabilities.clone()
    };

    let limits = &ctx.suite.limits;
    let profile = &ctx.suite.profile;
    Ok(serde_json::json!({
        "protocolVersion": 1,
        "identity": {
            "experimentId": ctx.suite.id,
            "trialId": trial.trial_id,
            "taskId": trial.task_id,
            "replication": trial.repetition
        },
        "workspace": {
            "root": workspace.path.to_string_lossy().into_owned(),
            "revision": format!("git:{}", ctx.preflight.revision_sha),
            "scope": ctx.suite.scope
        },
        "task": {
            "prompt": prompt,
            "promptFile": null_value(),
            "taskVersion": task.version,
            "taskHash": task_hash
        },
        "condition": {
            "retrievalMode": retrieval_mode,
            "requiredCapabilities": required_capabilities,
            "mcp": mcp,
            "guidanceOverlay": {
                "enabled": retrieval_mode == "repoise",
                "description": if retrieval_mode == "repoise" {
                    "managed Repoise retrieval guidance present in the trial workspace (when installed)"
                } else {
                    "managed Repoise guidance removed from the trial workspace (baseline)"
                }
            }
        },
        "profile": {
            "harness": profile.harness,
            "provider": profile.provider,
            "model": profile.model,
            "reasoning": profile.reasoning,
            "compaction": profile.compaction,
            "sampling": profile.sampling
        },
        "limits": {
            "wallClockMs": limits
                .wall_clock_ms
                .unwrap_or(super::suite::DEFAULT_TRIAL_WALL_CLOCK_MS),
            "maxIterations": limits.max_iterations,
            "maxToolCalls": limits.max_tool_calls,
            "tokenBudget": limits.token_budget,
            "costBudgetUsd": limits.cost_budget_usd,
            "maxEventBytes": limits.max_event_bytes,
            "maxEvents": limits.max_events
        },
        "outputs": {
            "artifactDir": ctx.layout.adapter_dir(&trial.trial_id).to_string_lossy().into_owned(),
            "eventsFile": ctx
                .layout
                .adapter_dir(&trial.trial_id)
                .join("events.ndjson")
                .to_string_lossy()
                .into_owned(),
            "resultFile": ctx
                .layout
                .adapter_dir(&trial.trial_id)
                .join("result.json")
                .to_string_lossy()
                .into_owned()
        }
    }))
}

/// Artifact-safe copy of the trial request: the live request carries the
/// resolved `condition.mcp.env` values (e.g. the embedding endpoint/API-key),
/// but the names-only artifact contract means `request.json` stores them as
/// a placeholder. The unredacted request goes only to the host bridge over
/// stdin, and the recorded `requestHash` hashes this redacted form so it
/// matches the artifact on disk.
fn redact_request(request: &Value) -> Value {
    let mut redacted = request.clone();
    if let Some(env) = redacted
        .get_mut("condition")
        .and_then(|condition| condition.get_mut("mcp"))
        .and_then(|mcp| mcp.get_mut("env"))
        .and_then(Value::as_object_mut)
    {
        for value in env.values_mut() {
            *value = Value::from("[REDACTED]");
        }
    }
    redacted
}

/// Trial MCP server environment: the trial cache directory plus the
/// embedding endpoint/API-key variables declared in the root config. The
/// MCP server resolves those from its own process env for hybrid search,
/// exactly like the coordinator's index child does; without them a hybrid
/// query would silently degrade to lexical. Unset variables are omitted:
/// lexical conditions need no embedding, and a hybrid trial whose index has
/// no published vectors already fails setup (vector gate).
fn mcp_server_env(
    cache_dir: &Path,
    embedding_endpoint_env: Option<&str>,
    embedding_api_key_env: Option<&str>,
) -> Value {
    mcp_server_env_with(
        cache_dir,
        embedding_endpoint_env,
        embedding_api_key_env,
        &|name| std::env::var(name).ok(),
    )
}

/// `mcp_server_env` with an injectable environment lookup (tests).
fn mcp_server_env_with(
    cache_dir: &Path,
    embedding_endpoint_env: Option<&str>,
    embedding_api_key_env: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Value {
    let mut env = serde_json::Map::new();
    env.insert(
        crate::CACHE_ENV_VAR.to_string(),
        Value::from(cache_dir.to_string_lossy().into_owned()),
    );
    for name in [embedding_endpoint_env, embedding_api_key_env]
        .into_iter()
        .flatten()
    {
        if let Some(value) = lookup(name) {
            env.insert(name.to_string(), Value::from(value));
        }
    }
    Value::Object(env)
}

/// Removes only the managed Repoise guidance from a baseline trial
/// workspace (the user's checkout is never touched). A conflict means the
/// managed guidance cannot be verified absent, so the baseline check fails.
fn baseline_guidance(workspace: &Path) -> Result<Value, Error> {
    match crate::overlay::uninstall(workspace, false) {
        Ok(outcome) if outcome.conflicts.is_empty() => Ok(serde_json::json!({
            "retrieval": "baseline",
            "overlayRemoved": outcome.manifest_removed,
            "removedFiles": outcome.removed_files,
            "removedBlocks": outcome.removed_blocks,
            "conflicts": outcome.conflicts
        })),
        Ok(outcome) => Err(Error::Init(format!(
            "baseline guidance verification failed: {} managed overlay conflict(s); the \
             baseline workspace still carries Repoise guidance",
            outcome.conflicts.len()
        ))),
        Err(err) if err.to_string().contains("no overlay manifest") => Ok(serde_json::json!({
            "retrieval": "baseline",
            "overlayRemoved": false,
            "removedFiles": [],
            "removedBlocks": [],
            "conflicts": []
        })),
        Err(err) => Err(Error::Init(format!(
            "baseline overlay uninstall failed: {err}"
        ))),
    }
}

/// Records the Repoise guidance state of a repoise trial workspace.
fn repoise_guidance(workspace: &Path) -> Value {
    let overlay = crate::overlay::load_manifest(workspace);
    serde_json::json!({
        "retrieval": "repoise",
        "overlayPresent": overlay.is_ok(),
        "templateVersion": overlay.as_ref().ok().map(|m| m.template_version.clone()),
        "agentsMdHash": hash_optional(workspace.join("AGENTS.md"))
    })
}

fn hash_optional(path: PathBuf) -> Option<String> {
    std::fs::read(&path).ok().map(crate::hash::sha256_hex)
}

/// Mode enforcement record: the requested mode is always logged; the
/// effective mode is only verifiable through adapter tool telemetry, and is
/// declared unverified otherwise (a degraded lexical call is never counted
/// as hybrid execution).
fn host_elapsed_ms(host_result: &Value) -> Option<u128> {
    host_result
        .get("elapsedMs")
        .and_then(Value::as_f64)
        .and_then(|value| (value >= 0.0).then_some(value.round() as u128))
}

/// The adapter's observed harness version for this trial: the Cline adapter
/// emits a `harness_version` note event carrying `data.revision` when the
/// version probe succeeded. Null when the adapter could not resolve it (or
/// the adapter does not report it), so drift detection never invents a
/// version.
fn observed_harness_version(host_result: &Value) -> Value {
    host_result
        .get("events")
        .and_then(Value::as_array)
        .and_then(|events| {
            events.iter().find(|event| {
                event.get("t").and_then(Value::as_str) == Some("note")
                    && event.get("code").and_then(Value::as_str) == Some("harness_version")
            })
        })
        .and_then(|event| event.pointer("/data/revision"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Summarizes one trial's MCP server audit sink (the coordinator's
/// server-side observation of the trial's pinned `repoise mcp` process).
/// The raw NDJSON stays in the trial directory; this summary is what the
/// report consumes.
///
/// `status` semantics — missing evidence is never zero use or a pass:
/// - `unavailable`: the sink file is absent or unreadable (the server may
///   never have started, or could not open the sink);
/// - `observed`: at least one search tool call was recorded (a clean
///   `server_end` is recorded separately as `cleanShutdown`);
/// - `incomplete`: no search tool call was recorded and the audit stream
///   never reached a clean `server_end` (cancelled/killed server,
///   truncated write, or a broken stdio transport);
/// - `not_observed`: a clean, complete audit stream with no
///   `search_project_knowledge` tool calls and no malformed records (a
///   lost/truncated line could have been a search, so any malformed record —
///   including an `audit_error` marker replacing a dropped record — keeps
///   the stream `incomplete`);
///
/// A stream is complete only when every recorded server is matched: the
/// final `server_end` has reason `stdin_closed` and no `server_start` is
/// left open (the sink is append-only across re-spawns, so a later
/// cancelled/killed server without a final end leaves its tail unknown);
/// a `stdin_error`/`stdout_error` end, a missing `server_end`, or more
/// ends than starts all leave the stream incomplete.
///
/// Only measurements the server itself made are aggregated: per-tool call
/// counts, search success/failure, requested/effective retrieval modes and
/// degradation counts. Malformed records are counted, never propagated.
pub fn summarize_mcp_audit(path: &Path) -> Value {
    let mut notes: Vec<String> = Vec::new();
    let text: Option<String> = match fs::File::open(path) {
        Ok(file) => match file.metadata() {
            Ok(meta) if meta.len() > MAX_AUDIT_READ_BYTES => {
                notes.push(format!(
                    "audit sink larger than {MAX_AUDIT_READ_BYTES} bytes; not read"
                ));
                None
            }
            Ok(_) => match fs::read_to_string(path) {
                Ok(text) => Some(text),
                Err(err) => {
                    notes.push(format!("audit sink unreadable: {err}"));
                    None
                }
            },
            Err(err) => {
                notes.push(format!("audit sink unreadable: {err}"));
                None
            }
        },
        Err(err) => {
            notes.push(format!(
                "audit sink not found: {err} (the server may never have started, \
                 or it could not open the sink)"
            ));
            None
        }
    };
    let Some(text) = text else {
        return serde_json::json!({
            "schemaVersion": AUDIT_SCHEMA_VERSION,
            "source": AUDIT_SOURCE,
            "status": "unavailable",
            "notes": notes,
            "searches": null_value()
        });
    };

    let mut tool_calls = serde_json::Map::new();
    let mut searches_succeeded = 0u64;
    let mut searches_failed = 0u64;
    let mut searches_degraded = 0u64;
    let mut effective_modes: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut malformed = 0u64;
    let mut server_end: Option<Value> = None;
    let mut started = false;
    let mut open_servers = 0i64;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            malformed += 1;
            continue;
        };
        match record.get("kind").and_then(Value::as_str) {
            Some("server_start") => {
                started = true;
                open_servers += 1;
            }
            Some("server_end") => {
                open_servers -= 1;
                server_end = Some(record.get("reason").cloned().unwrap_or(Value::Null))
            }
            Some("tool_call") => {
                let tool = record
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                bump(&mut tool_calls, &tool);
                if tool == "search_project_knowledge" {
                    if record.get("success").and_then(Value::as_bool) == Some(true) {
                        searches_succeeded += 1;
                        if record.get("degraded").and_then(Value::as_bool) == Some(true) {
                            searches_degraded += 1;
                        }
                        if let Some(effective) = record
                            .get("effectiveMode")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        {
                            bump(&mut effective_modes, &effective);
                        }
                    } else {
                        searches_failed += 1;
                    }
                }
            }
            // A dropped record (the `audit_error` marker) could have been a
            // search, so it counts as malformed exactly like an unreadable
            // line.
            Some("audit_error") => malformed += 1,
            Some(_) | None => malformed += 1,
        }
    }
    // Completeness follows the function doc: a clean, fully matched stream.
    let clean =
        server_end.as_ref().and_then(Value::as_str) == Some("stdin_closed") && open_servers == 0;
    let succeeded = searches_succeeded;
    if malformed > 0 {
        notes.push(format!("{malformed} malformed audit record(s) skipped"));
    }
    if started && !clean {
        if open_servers > 0 {
            notes.push(format!(
                "audit stream is incomplete: {open_servers} server_start record(s) have no \
                 matching server_end (a later re-spawned server was cancelled, killed or \
                 its final write was truncated); the stream after its last recorded \
                 event is unknown"
            ));
        } else if open_servers < 0 {
            notes.push(
                "audit stream is incomplete: more server_end records than server_start \
                 (the sink was tampered with or predates this server)"
                    .to_string(),
            );
        } else {
            match server_end.as_ref() {
                Some(reason) => notes.push(format!(
                    "audit stream is incomplete: server_end reason {reason} is not a clean \
                     shutdown (the stdio transport broke); the stream after the last \
                     recorded event is unknown"
                )),
                None => notes.push(
                    "audit stream is incomplete: no clean server_end record (the server was \
                     cancelled, killed or its final write was truncated)"
                        .to_string(),
                ),
            }
        }
    }
    if !started {
        notes.push(
            "no server_start record: the sink predates this server or was tampered with"
                .to_string(),
        );
    }
    let status = if succeeded > 0 || searches_failed > 0 {
        "observed"
    } else if clean && malformed == 0 {
        // A lost (malformed) line could have been a search: never report
        // "no searches happened" when part of the stream is unreadable.
        "not_observed"
    } else {
        "incomplete"
    };
    let mut searches = serde_json::Map::new();
    searches.insert("succeeded".to_string(), Value::from(succeeded));
    searches.insert("failed".to_string(), Value::from(searches_failed));
    searches.insert("degraded".to_string(), Value::from(searches_degraded));
    searches.insert("effective".to_string(), Value::Object(effective_modes));
    serde_json::json!({
        "schemaVersion": AUDIT_SCHEMA_VERSION,
        "source": AUDIT_SOURCE,
        "status": status,
        "cleanShutdown": clean,
        "toolCalls": Value::Object(tool_calls),
        "searches": Value::Object(searches),
        "malformedRecords": malformed,
        "notes": notes
    })
}

fn mode_record(condition: &Condition, host_result: &Value, server_audit: Option<&Value>) -> Value {
    let requested = if condition.retrieval_mode == "repoise" {
        condition.search_mode.clone()
    } else {
        None
    };
    if requested.is_none() {
        return serde_json::json!({
            "requested": null_value(),
            "effective": null_value(),
            "source": null_value(),
            "note": "baseline: no Repoise retrieval"
        });
    }
    // Server-side observation first: the trial's pinned MCP server wrote an
    // audit sink naming each tool call and the retrieval mode each completed
    // search actually reported. A pinned `--search-mode` argv or a passed
    // vector preflight is configuration, not observation — only a completed
    // hybrid search counts as observed hybrid.
    let Some(audit) = server_audit else {
        // Baseline or an older trial record without server-side audit.
        let tool_telemetry = host_result
            .pointer("/hello/capabilities/tool_telemetry")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if tool_telemetry {
            let events = host_result.get("events").and_then(Value::as_array);
            let used = events.is_some_and(|events| {
                events.iter().any(|event| {
                    matches!(
                        event.get("t").and_then(Value::as_str),
                        Some("tool_start") | Some("tool_end")
                    ) && event
                        .get("tool")
                        .and_then(Value::as_str)
                        .is_some_and(|tool| tool.contains("repoise"))
                })
            });
            return serde_json::json!({
                "requested": requested,
                "effective": if used { "observed" } else { "not_observed" },
                "source": "adapter telemetry",
                "note": "tool-call presence from the adapter tool telemetry event stream; the executed search mode is enforced by the pinned MCP server (a vectorless trial index fails setup)"
            });
        }
        return serde_json::json!({
            "requested": requested,
            "effective": null_value(),
            "source": "configuration only",
            "note": "unverified: no server-side audit sink and the adapter declares no tool telemetry; the pinned MCP server mode is the enforcement boundary, runtime degradation is not observable"
        });
    };
    let audit_status = audit
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    let effective = if audit_status == "observed" {
        audit
            .pointer("/searches/effective")
            .and_then(Value::as_object)
            .and_then(|modes| {
                let first = |name: &str| {
                    modes.iter().find(|(mode, count)| {
                        mode.as_str() == name && count.as_u64().unwrap_or(0) > 0
                    })
                };
                first("hybrid")
                    .or_else(|| first("lexical"))
                    .or_else(|| first("vectors-only"))
            })
            .map(|(mode, _)| mode.clone())
    } else {
        None
    };
    let note = match audit_status {
        "observed" => format!(
            "server-side observation: the trial's MCP server recorded tool calls; observed retrieval modes: {:?}",
            effective_modes_debug(audit)
        ),
        "not_observed" => {
            "server-side observation: the audit stream is complete (clean server end) but recorded no \
             search_project_knowledge calls; the configured mode was not exercised"
                .to_string()
        }
        "incomplete" => {
            "server-side observation incomplete: the audit stream never reached a clean server end \
             (cancellation, kill or truncation); observed calls so far are reported, but absence of \
             evidence is not evidence of no use"
                .to_string()
        }
        _ => {
            "server-side observation unavailable: the trial's audit sink is absent or unreadable; \
             the absence of audit records is not evidence of no tool use"
                .to_string()
        }
    };
    serde_json::json!({
        "requested": requested,
        "effective": effective,
        "source": AUDIT_SOURCE,
        "observationStatus": audit_status,
        "note": note
    })
}

/// The per-mode counts of completed searches in a summarized audit sink
/// (debug display for the mode record note).
fn effective_modes_debug(audit: &Value) -> Vec<String> {
    audit
        .pointer("/searches/effective")
        .and_then(Value::as_object)
        .map(|modes| {
            modes
                .iter()
                .map(|(mode, count)| format!("{mode}={}", count.as_u64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default()
}

struct IndexInfo {
    generation_id: i64,
    manifest_hash: String,
    vectors_total: u64,
    vectors_pending: u64,
    vectors_failed: u64,
    elapsed_ms: u128,
}

/// A hybrid/vectors-only condition needs a fully published vector set: at
/// least one vector, nothing left pending (budget/cancel) and nothing
/// failed (batch failures after retries). A partially embedded index must
/// not be recorded as hybrid. The pending/failed counts come from the
/// embedding session of `repoise index`, which only ever handles chunks
/// eligible under the configured embedding scope (docs, or docs + code), so
/// this per-trial gate is scope-aware by construction: config and other
/// lexical-only chunks never block a hybrid trial (the same denominator
/// fix as the root preflight's scope-aware coverage).
fn index_viable_for_vectors(index: &IndexInfo) -> bool {
    index.vectors_total > 0 && index.vectors_pending == 0 && index.vectors_failed == 0
}

/// Failure of the bounded trial-index build: the stable `reason` recorded in
/// the trial (always distinct from an agent `timeout` — setup time is never
/// charged to the agent interval) and the bounded, secret-redacted `detail`.
struct SetupIndexFailure {
    reason: &'static str,
    detail: String,
}

/// One owned setup subprocess's outcome: its exit status plus the bounded
/// stdout/stderr captured by draining both pipes while it ran.
#[derive(Debug)]
struct SetupChild {
    status: ExitStatus,
    output: SetupOutput,
}

/// The bounded stdout/stderr tail of one setup child plus whether both drains
/// reached EOF. `drained: false` means a process outside the terminated setup
/// tree still held a pipe when the capture was taken, so the streams are a
/// partial tail and not the whole output.
#[derive(Debug)]
struct SetupOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    drained: bool,
}

impl SetupOutput {
    /// Renders the capture for a recorded trial diagnostic: the bounded tail
    /// of both streams, explicitly marked when the drains never reached EOF.
    fn diagnostic(&self) -> String {
        let stdout = String::from_utf8_lossy(&self.stdout);
        let stderr = String::from_utf8_lossy(&self.stderr);
        let mut text = match (stdout.is_empty(), stderr.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout.into_owned(),
            (true, false) => stderr.into_owned(),
            (false, false) => format!("stdout: {stdout}\nstderr: {stderr}"),
        };
        if !self.drained {
            text.push_str(
                " [truncated: the setup child's process tree was terminated \
                 while something outside it still held the pipe]",
            );
        }
        text
    }
}

/// Why a bounded setup wait ended before its child exited. The child is
/// killed and reaped before the failure is returned.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SetupChildFailure {
    /// The run was interrupted (operator cancel).
    Interrupted,
    /// The setup deadline elapsed.
    TimedOut,
    /// A wait on the child failed; it was killed.
    Io(String),
}

/// Process-group ownership for the bounded setup child (Unix).
///
/// The workspace denies `unsafe_code`; this module is the repository's single
/// documented exception (see `AGENTS.md`) and locally allows it for exactly
/// one FFI call. Putting the setup child in its own process group is what
/// makes the coordinator's bounded kill reach the child's whole tree: a
/// descendant of the index build must never outlive the experiment's
/// cancellation, and one that survived would also keep the inherited output
/// pipes open and stall the capture. Group separation itself uses the safe
/// std `CommandExt::process_group` (which std applies between `fork` and
/// `exec`), so the only FFI the boundary needs is the group signal.
#[cfg(unix)]
mod setup_process_group {
    #![allow(unsafe_code)]

    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// Makes the setup child lead a new process group, so the process group id
    /// equals the pid the kill path signals.
    pub(super) fn lead_new_process_group(command: &mut Command) {
        command.process_group(0);
    }

    /// Sends `SIGKILL` to the whole process group led by `pid`, reporting
    /// whether the group existed.
    ///
    /// Safety: `pid` must be the pid of a child this process spawned through
    /// [`lead_new_process_group`] and has not yet reaped, which makes it a
    /// valid process group id belonging to that child's tree. The call passes
    /// no pointers and touches no Rust runtime state; `libc::killpg` is
    /// async-signal-safe and its return value is only read as a success flag.
    pub(super) fn kill_group(pid: u32) -> bool {
        let Ok(pgid) = i32::try_from(pid) else {
            return false;
        };
        // Safety: `pgid` is the process group this process created for its own
        // setup child, per the invariant documented above.
        unsafe { libc::killpg(pgid, libc::SIGKILL) == 0 }
    }
}

/// Best-effort termination of everything the setup child spawned.
///
/// Unix signals the setup child's own process group (one syscall, no helper
/// binary); Windows walks the recorded tree with `taskkill /T`, matching the
/// host bridge convention. `repoise index` forks nothing of its own — parsing
/// and provider calls run in-process — so this exists for a descendant that
/// outlived the index child (a wrapper script, a helper process), never for a
/// broad process-name kill.
///
/// Invariant: **the direct child must be terminated but not yet reaped** when
/// this runs, and `force_kill_setup_child` is its only caller. That is what
/// makes the Unix target provably our own group (a group is only ever signalled
/// while its leader still holds it), and on Windows it is what lets `taskkill
/// /T` find the tree at all, since it walks from a live root. A group id can be
/// recycled once its last member dies, so this function deliberately never
/// signals after a reap: a descendant of an already-reaped child is therefore
/// **not** terminated, on any platform, and the drain grace is the
/// platform-independent backstop for the pipes it still holds.
fn kill_setup_tree(pid: u32) {
    #[cfg(unix)]
    let _ = setup_process_group::kill_group(pid);
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .output();
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Spawns one owned setup child: null stdin and piped stdout/stderr that
/// `wait_setup_child` always drains and reaps (normal exit, or force-kill of
/// its whole tree at the deadline/interrupt), so no setup child or descendant
/// can outlive the coordinator and a full pipe cannot deadlock the wait. On
/// Unix the child leads its own process group so the kill reaches its tree.
fn spawn_setup_child(command: &mut Command) -> Result<Child, String> {
    #[cfg(unix)]
    setup_process_group::lead_new_process_group(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())
}

/// One setup pipe: the bounded tail a draining reader keeps, plus the
/// reader's completion flag.
#[derive(Default)]
struct SetupPipe {
    kept: Mutex<Vec<u8>>,
    drained: AtomicBool,
}

impl SetupPipe {
    /// Takes the bytes captured so far. Readers publish as they go, so a
    /// waiter never has to join a reader to see the current tail (and never
    /// blocks on a pipe something outside the tree still holds).
    fn take(&self) -> Vec<u8> {
        let mut kept = self.kept.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *kept)
    }
}

fn pipes_drained(pipes: [&Arc<SetupPipe>; 2]) -> bool {
    pipes.iter().all(|pipe| pipe.drained.load(Ordering::SeqCst))
}

/// Reads one setup pipe to EOF, keeping only the final
/// `MAX_SETUP_DIAGNOSTIC_BYTES` bytes: the tail holds a stuck child's last
/// progress/error lines, and unbounded capture is not acceptable for
/// diagnostics that may be recorded into a trial. The tail is published as it
/// is read and `drained` is set only at EOF, so a waiter can tell a closed
/// pipe from one an escaped process still holds open.
fn drain_setup_pipe(pipe: impl Read + Send + 'static, sink: Arc<SetupPipe>) {
    let mut reader = BufReader::new(pipe);
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut kept = sink.kept.lock().unwrap_or_else(|err| err.into_inner());
                kept.extend_from_slice(&chunk[..n]);
                if kept.len() > MAX_SETUP_DIAGNOSTIC_BYTES as usize {
                    let drop = kept.len() - MAX_SETUP_DIAGNOSTIC_BYTES as usize;
                    kept.drain(..drop);
                }
            }
        }
    }
    sink.drained.store(true, Ordering::SeqCst);
}

/// Collects a setup capture once its child is gone, giving both drains
/// `grace` in total to reach EOF.
///
/// A terminated process tree closes every inherited pipe, so the drains finish
/// within one poll. When they do not, a process outside the terminated tree
/// still holds a pipe and nothing here can reach it (see `kill_setup_tree`), so
/// the only honest outcomes are the grace and the truncated tail: the grace is
/// never exceeded and never extended (a successful build passes the shorter
/// `SETUP_SUCCESS_DRAIN`), and when it expires the partial capture is returned
/// and marked truncated. Joining the readers instead would let a single escaped
/// process turn the bounded setup deadline into an unbounded wait — the exact
/// failure this wait exists to prevent. Any reader left running ends when its
/// pipe closes.
fn collect_setup_output(
    stdout: &Arc<SetupPipe>,
    stderr: &Arc<SetupPipe>,
    grace: Duration,
) -> SetupOutput {
    let deadline = Instant::now() + grace;
    let pipes = [stdout, stderr];
    while !pipes_drained(pipes) && Instant::now() < deadline {
        std::thread::sleep(SETUP_DRAIN_POLL);
    }
    SetupOutput {
        stdout: stdout.take(),
        stderr: stderr.take(),
        drained: pipes_drained(pipes),
    }
}

/// Bounded wait on an owned setup child: polls until the child exits, the
/// setup deadline elapses, or the run is interrupted. On the deadline or an
/// interrupt the child's whole process tree is killed and the direct child is
/// reaped before the failure is returned, so an unattended run can never hang
/// in setup, no descendant can outlive the cancel, and the child's scope lock
/// (the OS lock it held for the trial workspace) is released on death.
fn wait_setup_child(
    child: &mut Child,
    deadline: Instant,
    interrupted: &AtomicBool,
) -> Result<SetupChild, (SetupChildFailure, SetupOutput)> {
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout = Arc::new(SetupPipe::default());
    let stderr = Arc::new(SetupPipe::default());
    // Deliberately detached readers: the capture is shared, so the wait stays
    // bounded even when a pipe outlives the tree (see `collect_setup_output`).
    std::thread::spawn({
        let stdout = Arc::clone(&stdout);
        move || drain_setup_pipe(stdout_pipe, stdout)
    });
    std::thread::spawn({
        let stderr = Arc::clone(&stderr);
        move || drain_setup_pipe(stderr_pipe, stderr)
    });
    let wait = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if interrupted.load(Ordering::SeqCst) {
                    break Err(SetupChildFailure::Interrupted);
                } else if Instant::now() >= deadline {
                    break Err(SetupChildFailure::TimedOut);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(err) => break Err(SetupChildFailure::Io(err.to_string())),
        }
    };
    match wait {
        Ok(status) => {
            // A descendant may have outlived the child and still hold the
            // inherited pipes, and it cannot be reached any more: the direct
            // child is reaped, so its group is no longer provably ours. A
            // successful build is not worth waiting for on that account — its
            // result is known and its diagnostic discarded — so it drains only
            // briefly and the tail is reported truncated.
            let grace = if status.success() {
                SETUP_SUCCESS_DRAIN
            } else {
                SETUP_DRAIN_GRACE
            };
            Ok(SetupChild {
                status,
                output: collect_setup_output(&stdout, &stderr, grace),
            })
        }
        Err(failure) => {
            force_kill_setup_child(child);
            // The tree is gone, so every pipe it held is closed and the drains
            // finish; the (possibly partial) capture comes back for bounded
            // diagnostics. No further tree kill here: the direct child has just
            // been reaped, so its group is no longer provably ours.
            let output = collect_setup_output(&stdout, &stderr, SETUP_DRAIN_GRACE);
            Err((failure, output))
        }
    }
}

/// Terminates an owned setup child's whole process tree and reaps the direct
/// child. The tree sweep comes first, while the direct child is still
/// unreaped and its process group is therefore provably still ours. The
/// guaranteed kill is then std's own (`Child::kill`: SIGKILL on Unix,
/// TerminateProcess on Windows), which needs no helper binary — a minimal
/// image without `kill`/procps or a denied `taskkill` can never turn the
/// following `wait` into an unbounded block and silently defeat the setup
/// deadline. Only the direct child is reaped: descendants are reaped by the
/// init process once the group signal takes them.
fn force_kill_setup_child(child: &mut Child) {
    kill_setup_tree(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Replaces every occurrence of a known secret value (e.g. an embedding
/// API key that may echo into a setup child's stderr through the inherited
/// process environment) with a placeholder, so recorded setup diagnostics
/// stay shareable.
fn redact_secret_values(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Builds the trial worktree index through the same `repoise index`
/// operation (setup time, outside the timed agent interval; the experiment
/// cache directory is declared in the manifest). Setup is bounded by its
/// own limit (`limits.setupWallClockMs`, default 30 minutes — separate
/// from, and additive to, the agent `wallClockMs`) with the run's
/// interrupt state checked before the child starts and while it runs: on
/// the bound or an interrupt the owned child's whole process tree is killed
/// and the direct child reaped, and the failure carries a stable setup
/// reason (`setup_timeout` / `setup_interrupted`), never an agent timeout.
fn build_trial_index(
    ctx: &RunContext,
    workspace: &Path,
    interrupted: &AtomicBool,
) -> Result<IndexInfo, SetupIndexFailure> {
    let started = Instant::now();
    // An interrupt that already landed is never answered with new setup work:
    // the child is not started at all (so it cannot spawn a tree to clean up),
    // and the trial keeps the same stable setup reason as an interrupt that
    // arrives while the child runs.
    if interrupted.load(Ordering::SeqCst) {
        return Err(SetupIndexFailure {
            reason: "setup_interrupted",
            detail: "the run was interrupted before index setup started; no setup \
                     child was launched and no agent time was charged"
                .to_string(),
        });
    }
    let setup_limit_ms = ctx
        .suite
        .limits
        .setup_wall_clock_ms
        .unwrap_or(super::suite::DEFAULT_SETUP_WALL_CLOCK_MS);
    let deadline = started + Duration::from_millis(setup_limit_ms);
    let mut command = Command::new(&ctx.self_exe);
    command
        .arg("index")
        .arg(workspace)
        .arg("--json")
        .env(crate::CACHE_ENV_VAR, &ctx.layout.cache_dir);
    if ctx.preflight.snapshot_kind == "commit" {
        command.arg("--committed");
    }
    // The child inherits the coordinator's process environment, where the
    // embedding credentials named in the root config live: redact those
    // values from any captured setup diagnostics.
    let mut secrets: Vec<String> = Vec::new();
    for name in [
        ctx.preflight.embedding_endpoint_env.as_deref(),
        ctx.preflight.embedding_api_key_env.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(value) = std::env::var(name) {
            secrets.push(value);
        }
    }
    let mut child = match spawn_setup_child(&mut command) {
        Ok(child) => child,
        Err(err) => {
            return Err(SetupIndexFailure {
                reason: "index_build_failed",
                detail: format!("setup index child spawn failed: {err}"),
            });
        }
    };
    let child = match wait_setup_child(&mut child, deadline, interrupted) {
        Ok(child) => child,
        Err((failure, output)) => {
            let detail = redact_secret_values(&output.diagnostic(), &secrets);
            return Err(match failure {
                SetupChildFailure::Interrupted => SetupIndexFailure {
                    reason: "setup_interrupted",
                    detail: format!(
                        "the run was interrupted during index setup; the setup \
                         child's process tree was killed and the child reaped: {detail}"
                    ),
                },
                SetupChildFailure::TimedOut => SetupIndexFailure {
                    reason: "setup_timeout",
                    detail: format!(
                        "index setup exceeded the {setup_limit_ms} ms setup limit; \
                         the setup child's process tree was killed and the child \
                         reaped: {detail}"
                    ),
                },
                SetupChildFailure::Io(err) => SetupIndexFailure {
                    reason: "index_build_failed",
                    detail: format!("setup child wait failed: {err}"),
                },
            });
        }
    };
    if !child.status.success() {
        let detail = redact_secret_values(&child.output.diagnostic(), &secrets);
        return Err(SetupIndexFailure {
            reason: "index_build_failed",
            detail: format!(
                "index exited {}: {detail}",
                child.status.code().unwrap_or(-1)
            ),
        });
    }
    let stdout = String::from_utf8_lossy(&child.output.stdout);
    let value: Value = serde_json::from_str(stdout.trim())
        .or_else(|_| {
            stdout
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .and_then(|line| serde_json::from_str(line).ok())
                .ok_or_else(|| "index produced no JSON output".to_string())
        })
        .map_err(|err| SetupIndexFailure {
            reason: "index_build_failed",
            detail: format!("index produced no parseable JSON output: {err}"),
        })?;
    Ok(IndexInfo {
        generation_id: value["generation_id"].as_i64().unwrap_or(0),
        manifest_hash: value["manifest_hash"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        vectors_total: value["vectors_total"].as_u64().unwrap_or(0),
        vectors_pending: value["embedding"]["pending"].as_u64().unwrap_or(0),
        vectors_failed: value["embedding"]["failed"].as_u64().unwrap_or(0),
        elapsed_ms: started.elapsed().as_millis(),
    })
}

struct HostRun {
    result: Value,
    status: String,
    reason: Option<String>,
}

/// Spawns the host bridge for one trial, drives cancellation, and returns
/// the host result (or `Value::Null` with a coordinator status when the
/// bridge produced none).
fn run_host(
    ctx: &RunContext,
    trial: &Trial,
    request: &Value,
    trial_dir: &Path,
    interrupted: &AtomicBool,
) -> Result<HostRun, Error> {
    let request_line =
        serde_json::to_string(request).map_err(|err| Error::Json(err.to_string()))?;
    let adapter_dir = ctx.layout.adapter_dir(&trial.trial_id);

    let mut command = Command::new(&ctx.preflight.node);
    command
        .arg(&ctx.preflight.bridge)
        .arg(&ctx.preflight.runner);
    for arg in &ctx.suite.adapter.args {
        command.arg(arg);
    }
    let mut env = std::collections::HashMap::new();
    for name in ["PATH", "HOME", "USERPROFILE", "SystemRoot", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            env.insert(name.to_string(), value);
        }
    }
    let names: Vec<String> = ctx
        .adapter_env
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    env.insert("ADAPTER_ENV_VARS".into(), names.join(",").into());
    for (name, value) in &ctx.adapter_env {
        env.insert(name.clone(), value.clone().into());
    }
    let mut child = command
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            Error::Init(format!(
                "{}: host bridge spawn failed: {err}",
                trial.trial_id
            ))
        })?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    if let Err(err) = stdin
        .write_all(format!("{request_line}\n").as_bytes())
        .map_err(Error::Io)
    {
        // The bridge is running; never leave it behind on a request failure.
        force_kill(&mut child, &adapter_dir);
        return Err(err);
    }
    // Stdin stays open: a later `cancel` control line is the graceful
    // cross-platform cancellation channel (no signal needed on Windows).

    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_handle = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = BufReader::new(stdout_pipe).read_to_end(&mut all);
        all
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = BufReader::new(stderr_pipe).read_to_end(&mut all);
        all
    });

    // The per-trial wall bound is always in effect: the suite value, or the
    // coordinator default when omitted (the host arms no timeout on its own).
    let wall_clock_ms = ctx
        .suite
        .limits
        .wall_clock_ms
        .unwrap_or(super::suite::DEFAULT_TRIAL_WALL_CLOCK_MS);
    let watchdog_deadline =
        Instant::now() + Duration::from_millis(wall_clock_ms) + OUTER_WATCHDOG_MARGIN;
    let mut cancel_started: Option<Instant> = None;
    let mut watchdog_fired = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if cancel_started.is_none() && interrupted.load(Ordering::SeqCst) {
                    cancel_started = Some(Instant::now());
                    let _ = stdin.write_all(b"cancel\n");
                    let _ = stdin.flush();
                }
                if let Some(started_at) = cancel_started
                    && started_at.elapsed() >= CANCEL_GRACE
                {
                    force_kill(&mut child, &adapter_dir);
                    break;
                } else if Instant::now() >= watchdog_deadline {
                    watchdog_fired = true;
                    force_kill(&mut child, &adapter_dir);
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                force_kill(&mut child, &adapter_dir);
                return Err(Error::Init(format!("{}: {err}", trial.trial_id)));
            }
        }
    }
    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let host_log = trial_dir.join("host.log");
    for line in String::from_utf8_lossy(&stderr_bytes).lines() {
        let _ = artifacts::append_line(&host_log, line);
    }
    if watchdog_fired {
        let _ = artifacts::append_line(
            &host_log,
            "coordinator watchdog: forced the host bridge and its tree after the outer deadline",
        );
    }

    let result = artifacts::read_to_string(&adapter_dir.join("result.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .or_else(|| {
            String::from_utf8_lossy(&stdout_bytes)
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .and_then(|line| serde_json::from_str(line).ok())
        });
    let result = result.unwrap_or(Value::Null);
    let cancelled = cancel_started.is_some();
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if cancelled {
                "cancelled".to_string()
            } else {
                "infra_error".to_string()
            }
        });
    // Adapter host statuses collapse onto the bench trial vocabulary:
    // protocol/adapter failures and wall-clock timeouts are trial errors.
    let status = if matches!(status.as_str(), "completed" | "cancelled" | "infra_error") {
        status
    } else {
        "error".to_string()
    };
    let reason = result
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            if watchdog_fired {
                Some("host_watchdog".into())
            } else if cancelled && result.is_null() {
                Some("coordinator_interrupt".into())
            } else if result.is_null() {
                Some("no_host_result".into())
            } else {
                None
            }
        });
    Ok(HostRun {
        result,
        status,
        reason,
    })
}

/// Force-kills the bridge and the recorded adapter child tree (best effort).
fn force_kill(child: &mut Child, adapter_dir: &Path) {
    let pid = child.id();
    if cfg!(windows) {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .output();
    } else {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .output();
        // Best-effort sweep of the adapter's own recorded process group.
        if let Ok(raw) = std::fs::read_to_string(adapter_dir.join("child-pid.txt"))
            && let Ok(child_pid) = raw.trim().parse::<i32>()
            && child_pid > 1
        {
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{child_pid}")])
                .output();
        }
    }
    let _ = child.wait();
}

/// Progress line: human text on stdout, JSON-ish on stderr under --json.
pub fn progress(json: bool, message: &str) {
    if json {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
}

/// The UTC RFC-3339 timestamp used across manifests and reports.
pub fn now_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(secs / 86_400);
    let hour = secs % 86400 / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Gregorian calendar date from days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days` algorithm).
fn civil_from_days(secs: u64) -> (u64, u32, u32) {
    let z = secs as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if month <= 2 { y + 1 } else { y }) as u64, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_info(total: u64, pending: u64, failed: u64) -> IndexInfo {
        IndexInfo {
            generation_id: 1,
            manifest_hash: "hash".into(),
            vectors_total: total,
            vectors_pending: pending,
            vectors_failed: failed,
            elapsed_ms: 0,
        }
    }

    #[test]
    fn hybrid_gate_requires_a_fully_published_vector_set() {
        assert!(index_viable_for_vectors(&index_info(42, 0, 0)));
        // No vectors at all.
        assert!(!index_viable_for_vectors(&index_info(0, 0, 0)));
        // Budget/cancel left inputs pending.
        assert!(!index_viable_for_vectors(&index_info(42, 3, 0)));
        // A partly failed embedding run (some batches failed after retries)
        // must not be recorded as hybrid.
        assert!(!index_viable_for_vectors(&index_info(42, 0, 2)));
    }

    #[test]
    fn redact_request_replaces_mcp_env_values_only() {
        let request = serde_json::json!({
            "schemaVersion": 1,
            "task": { "id": "task-1", "version": "1" },
            "scope": "read",
            "condition": {
                "retrieval": "repoise",
                "mcp": {
                    "argv": ["repoise", "mcp"],
                    "env": {
                        "REPOISE_CACHE_DIR": "/tmp/bench-cache",
                        "OPENAI_API_KEY": "sk-secret"
                    }
                }
            },
            "limits": { "wallClockMs": 900000 }
        });
        let redacted = redact_request(&request);
        // Names are kept, every env value is replaced.
        assert_eq!(
            redacted["condition"]["mcp"]["env"]["REPOISE_CACHE_DIR"],
            "[REDACTED]"
        );
        assert_eq!(
            redacted["condition"]["mcp"]["env"]["OPENAI_API_KEY"],
            "[REDACTED]"
        );
        // The live request stays untouched, everything else is preserved.
        assert_eq!(
            request["condition"]["mcp"]["env"]["OPENAI_API_KEY"],
            "sk-secret"
        );
        assert_eq!(redacted["limits"]["wallClockMs"], 900000);
        assert_eq!(redacted["task"]["id"], "task-1");

        // A baseline request has no mcp section: unchanged.
        let baseline = serde_json::json!({ "condition": { "retrieval": "baseline" } });
        assert_eq!(redact_request(&baseline), baseline);
    }

    /// The bridge reports `elapsedMs` as a fractional millisecond value
    /// (`hrtime`-derived), so it must be read as a float and rounded —
    /// `as_u64` rejects every non-integer and would force the coordinator
    /// fallback for every trial.
    #[test]
    fn host_elapsed_ms_reads_fractional_values() {
        assert_eq!(
            host_elapsed_ms(&serde_json::json!({ "elapsedMs": 1234.567 })),
            Some(1235)
        );
        assert_eq!(
            host_elapsed_ms(&serde_json::json!({ "elapsedMs": 0.4 })),
            Some(0)
        );
        assert_eq!(
            host_elapsed_ms(&serde_json::json!({ "elapsedMs": 1000 })),
            Some(1000)
        );
        assert_eq!(
            host_elapsed_ms(&serde_json::json!({ "elapsedMs": -5.2 })),
            None
        );
        assert_eq!(
            host_elapsed_ms(&serde_json::json!({ "elapsedMs": "fast" })),
            None
        );
        assert_eq!(host_elapsed_ms(&serde_json::json!({})), None);
    }

    #[test]
    fn observed_harness_version_reads_the_probe_note_only() {
        // The adapter's resolved version arrives as a `harness_version` note.
        let host = serde_json::json!({
            "events": [
                { "t": "note", "code": "harness_version", "data": { "surface": "cli", "revision": "3.0.74" } },
                { "t": "note", "code": "something_else", "data": { "revision": "9.9.9" } }
            ]
        });
        assert_eq!(observed_harness_version(&host), serde_json::json!("3.0.74"));

        // No probe note (probe failed, or adapter silent) is null, never a guess.
        assert_eq!(
            observed_harness_version(&serde_json::json!({ "events": [] })),
            Value::Null
        );
        assert_eq!(
            observed_harness_version(&serde_json::json!({})),
            Value::Null
        );
    }
    #[test]
    fn mcp_env_carries_cache_and_embedding_variables() {
        // Simulated environment: the declared embedding variables are set.
        let lookup = |name: &str| match name {
            "REPOISE_BENCH_MCP_ENV_TEST_ENDPOINT_7F3A" => Some("https://embed.test/v1".to_string()),
            "REPOISE_BENCH_MCP_ENV_TEST_KEY_7F3A" => Some("sk-test".to_string()),
            _ => None,
        };
        let env = mcp_server_env_with(
            Path::new("/tmp/bench-cache"),
            Some("REPOISE_BENCH_MCP_ENV_TEST_ENDPOINT_7F3A"),
            Some("REPOISE_BENCH_MCP_ENV_TEST_KEY_7F3A"),
            &lookup,
        );
        assert_eq!(env[crate::CACHE_ENV_VAR], "/tmp/bench-cache");
        // The trial's MCP server must see the same embedding credentials the
        // coordinator's index child saw, or a hybrid query degrades to
        // lexical.
        assert_eq!(
            env["REPOISE_BENCH_MCP_ENV_TEST_ENDPOINT_7F3A"],
            "https://embed.test/v1"
        );
        assert_eq!(env["REPOISE_BENCH_MCP_ENV_TEST_KEY_7F3A"], "sk-test");

        // Unset variables are omitted (lexical conditions need none, and a
        // hybrid trial with no vectors fails setup instead).
        let env = mcp_server_env_with(
            Path::new("/tmp/bench-cache"),
            Some("REPOISE_BENCH_MCP_ENV_TEST_UNSET_7F3A"),
            None,
            &lookup,
        );
        assert!(env.get("REPOISE_BENCH_MCP_ENV_TEST_UNSET_7F3A").is_none());
    }

    #[test]
    fn mcp_argv_pins_search_mode_and_snapshot_mode() {
        let argv = mcp_argv(
            Path::new("/opt/repoise"),
            Path::new("/tmp/trial-worktree"),
            "lexical",
            true,
            None,
        );
        assert_eq!(
            argv,
            vec![
                "/opt/repoise".to_string(),
                "mcp".to_string(),
                "/tmp/trial-worktree".to_string(),
                "--search-mode".to_string(),
                "lexical".to_string(),
                "--committed".to_string()
            ]
        );
        let argv = mcp_argv(Path::new("repoise"), Path::new("wt"), "hybrid", false, None);
        assert_eq!(
            argv,
            vec![
                "repoise".to_string(),
                "mcp".to_string(),
                "wt".to_string(),
                "--search-mode".to_string(),
                "hybrid".to_string()
            ]
        );
        // The per-trial audit sink is appended only when designated.
        let argv = mcp_argv(
            Path::new("repoise"),
            Path::new("wt"),
            "hybrid",
            false,
            Some(Path::new("/tmp/trial/mcp-audit.ndjson")),
        );
        assert_eq!(
            argv,
            vec![
                "repoise".to_string(),
                "mcp".to_string(),
                "wt".to_string(),
                "--search-mode".to_string(),
                "hybrid".to_string(),
                "--audit-file".to_string(),
                "/tmp/trial/mcp-audit.ndjson".to_string()
            ]
        );
    }

    fn audit_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("repoise-bench-audit-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn write_audit(path: &Path, lines: &[&str]) {
        std::fs::write(path, lines.join("\n") + "\n").expect("write audit fixture");
    }

    #[test]
    fn summarize_mcp_audit_counts_observed_searches_and_modes() {
        let dir = audit_dir("observed");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start","server":{"repoId":"repo","worktreeId":"wt"}}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"hybrid","effectiveMode":"hybrid","degraded":false,"servedGeneration":7,"success":true,"durationMs":12}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"read_project_knowledge","requestedMode":null,"effectiveMode":null,"degraded":null,"servedGeneration":null,"success":true,"durationMs":3}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"project_knowledge_status","requestedMode":null,"effectiveMode":null,"degraded":null,"servedGeneration":null,"success":true,"durationMs":2}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"hybrid","effectiveMode":"lexical","degraded":true,"degradationReason":"degraded_to_lexical","servedGeneration":7,"success":true,"durationMs":5}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "observed");
        assert_eq!(summary["source"], "server-side observation");
        assert_eq!(summary["cleanShutdown"], true);
        assert_eq!(summary["toolCalls"]["search_project_knowledge"], 2);
        assert_eq!(summary["toolCalls"]["read_project_knowledge"], 1);
        assert_eq!(summary["toolCalls"]["project_knowledge_status"], 1);
        assert_eq!(summary["searches"]["succeeded"], 2);
        assert_eq!(summary["searches"]["failed"], 0);
        assert_eq!(summary["searches"]["degraded"], 1);
        assert_eq!(summary["searches"]["effective"]["hybrid"], 1);
        assert_eq!(summary["searches"]["effective"]["lexical"], 1);
        assert_eq!(summary["malformedRecords"], 0);
        assert!(summary["notes"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_missing_sink_is_unavailable() {
        let dir = audit_dir("missing");
        let path = dir.join(AUDIT_SINK_FILENAME);
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "unavailable");
        assert_eq!(summary["searches"], Value::Null);
        // The absence of records must be explained, not treated as zero use.
        let notes = summary["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|s| s.contains("not found")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_incomplete_without_clean_end() {
        let dir = audit_dir("incomplete");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"lexical","effectiveMode":"lexical","degraded":false,"success":true}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        // A recorded search exists, but the stream never ended cleanly
        // (cancellation/kill/truncation): the use is observed, the missing
        // clean end is reported as such, and absence of further evidence is
        // not evidence of no use.
        assert_eq!(summary["status"], "observed");
        assert_eq!(summary["cleanShutdown"], false);
        assert_eq!(summary["searches"]["succeeded"], 1);
        let notes = summary["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|s| s.contains("incomplete")))
        );
        // No search records and no clean end: incomplete, unknown — not
        // zero use.
        let partial = dir.join("partial.ndjson");
        write_audit(&partial, &[r#"{"schemaVersion":1,"kind":"server_start"}"#]);
        let partial_summary = summarize_mcp_audit(&partial);
        assert_eq!(partial_summary["status"], "incomplete");
        assert_eq!(partial_summary["searches"]["succeeded"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_not_observed_when_complete_but_no_search() {
        let dir = audit_dir("not_observed");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"read_project_knowledge","success":true}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "not_observed");
        assert_eq!(summary["cleanShutdown"], true);
        assert_eq!(summary["searches"]["succeeded"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_error_marker_keeps_stream_incomplete() {
        // An `audit_error` marker replaces a dropped record that could have
        // been a search: it counts as malformed, so even a complete, clean
        // stream is never `not_observed`.
        let dir = audit_dir("audit_error");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"audit_error"}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "incomplete");
        assert_eq!(summary["cleanShutdown"], true);
        assert_eq!(summary["malformedRecords"], 1);
        assert_eq!(summary["searches"]["succeeded"], 0);
        let notes = summary["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|s| s.contains("malformed")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_respawned_stream_keeps_counts() {
        // The host may re-spawn the pinned server inside one trial; the
        // append-only sink then holds two `server_start` records and one
        // final `server_end`. Counts must survive, and the earlier
        // records must not be lost.
        let dir = audit_dir("respawn");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"hybrid","effectiveMode":"hybrid","degraded":false,"success":true}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_error"}"#,
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"hybrid","effectiveMode":"lexical","degraded":true,"success":true}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "observed");
        assert_eq!(summary["cleanShutdown"], true);
        assert_eq!(summary["searches"]["succeeded"], 2);
        assert_eq!(summary["searches"]["degraded"], 1);
        assert_eq!(summary["searches"]["effective"]["hybrid"], 1);
        assert_eq!(summary["searches"]["effective"]["lexical"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_broken_transport_is_not_not_observed() {
        // A `server_end` with a non-`stdin_closed` reason means the stdio
        // transport broke: with no recorded searches the stream is
        // incomplete (unknown), never "no searches happened".
        let dir = audit_dir("transport");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"read_project_knowledge","success":true}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdout_error"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "incomplete");
        assert_eq!(summary["cleanShutdown"], false);
        assert_eq!(summary["searches"]["succeeded"], 0);
        let notes = summary["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|s| s.contains("stdout_error")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_malformed_record_blocks_not_observed() {
        // A garbled/truncated line between a clean start and end could have
        // been a search: the stream is incomplete, never not_observed.
        let dir = audit_dir("malformed-clean");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_know"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "incomplete");
        assert_eq!(summary["cleanShutdown"], true);
        assert_eq!(summary["searches"]["succeeded"], 0);
        assert_eq!(summary["malformedRecords"], 1);
        let notes = summary["notes"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|s| s.contains("malformed")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_respawn_without_final_end_is_incomplete() {
        // A re-spawned server that is cancelled/killed without a final
        // clean end leaves its tail unknown, even though an earlier server
        // ended cleanly: incomplete, never not_observed (zero use).
        let dir = audit_dir("respawn-open");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#,
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        assert_eq!(summary["status"], "incomplete");
        assert_eq!(summary["cleanShutdown"], false);
        assert_eq!(summary["searches"]["succeeded"], 0);
        let notes = summary["notes"].as_array().unwrap();
        assert!(notes.iter().any(|note| {
            note.as_str()
                .is_some_and(|s| s.contains("no matching server_end"))
        }));
        // More ends than starts (tampered or pre-existing sink) is not
        // clean either.
        let tampered = dir.join("tampered.ndjson");
        write_audit(
            &tampered,
            &[r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_closed"}"#],
        );
        let tampered_summary = summarize_mcp_audit(&tampered);
        assert_eq!(tampered_summary["status"], "incomplete");
        assert_eq!(tampered_summary["cleanShutdown"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_mcp_audit_counts_malformed_and_failed_searches() {
        let dir = audit_dir("malformed");
        let path = dir.join(AUDIT_SINK_FILENAME);
        write_audit(
            &path,
            &[
                r#"{"schemaVersion":1,"kind":"server_start"}"#,
                "not-json{",
                r#"{"schemaVersion":1,"kind":"tool_call","tool":"search_project_knowledge","requestedMode":"hybrid","effectiveMode":null,"degraded":null,"success":false}"#,
                r#"{"schemaVersion":1,"kind":"server_end","reason":"stdin_error"}"#,
            ],
        );
        let summary = summarize_mcp_audit(&path);
        // A failed search is still evidence the tool was invoked.
        assert_eq!(summary["status"], "observed");
        assert_eq!(summary["searches"]["failed"], 1);
        assert_eq!(summary["malformedRecords"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn repoise_condition() -> Condition {
        Condition {
            id: "repoise-hybrid".to_string(),
            retrieval_mode: "repoise".to_string(),
            search_mode: Some("hybrid".to_string()),
            required_capabilities: vec![],
        }
    }

    fn baseline_condition() -> Condition {
        Condition {
            id: "baseline".to_string(),
            retrieval_mode: "baseline".to_string(),
            search_mode: None,
            required_capabilities: vec![],
        }
    }

    #[test]
    fn mode_record_baseline_has_no_mode() {
        let record = mode_record(
            &baseline_condition(),
            &Value::Object(serde_json::Map::new()),
            None,
        );
        assert_eq!(record["requested"], Value::Null);
        assert_eq!(record["note"], "baseline: no Repoise retrieval");
    }

    #[test]
    fn mode_record_server_audit_observed_hybrid() {
        let audit = serde_json::json!({
            "status": "observed",
            "searches": { "succeeded": 1, "failed": 0, "degraded": 0, "effective": { "hybrid": 1 } }
        });
        let record = mode_record(
            &repoise_condition(),
            &Value::Object(serde_json::Map::new()),
            Some(&audit),
        );
        assert_eq!(record["requested"], "hybrid");
        assert_eq!(record["effective"], "hybrid");
        assert_eq!(record["source"], "server-side observation");
        assert_eq!(record["observationStatus"], "observed");
    }

    #[test]
    fn mode_record_server_audit_not_observed_is_not_a_pass() {
        let audit = serde_json::json!({ "status": "not_observed" });
        let record = mode_record(
            &repoise_condition(),
            &Value::Object(serde_json::Map::new()),
            Some(&audit),
        );
        // Configured hybrid, but the audit proves no search ran: the
        // effective mode is null, not "hybrid" and not "observed".
        assert_eq!(record["effective"], Value::Null);
        assert_eq!(record["observationStatus"], "not_observed");
        assert_eq!(record["source"], "server-side observation");
    }

    #[test]
    fn mode_record_unverified_without_audit_or_telemetry() {
        let host = serde_json::json!({
            "hello": { "capabilities": { "tool_telemetry": false } }
        });
        let record = mode_record(&repoise_condition(), &host, None);
        assert_eq!(record["effective"], Value::Null);
        assert_eq!(record["source"], "configuration only");
        assert!(record["note"].as_str().unwrap().contains("unverified"));
    }

    // --- Bounded, cancellable setup children (PR 2) ----------------------

    /// A child that ignores its arguments and stalls: Unix `sleep 30`,
    /// Windows `ping -n 31 127.0.0.1`.
    fn stall_command() -> Command {
        if cfg!(windows) {
            let mut command = Command::new("ping");
            command.args(["-n", "31", "127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        }
    }

    /// Prints one file to stdout: Unix `cat <file>`, Windows `cmd /c type`.
    fn file_print_command(path: &Path) -> Command {
        if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "type", &path.to_string_lossy()]);
            command
        } else {
            let mut command = Command::new("cat");
            command.arg(path);
            command
        }
    }

    fn temp_dir_for(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("repoise-bench-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A stalled setup child is killed and reaped at the setup deadline —
    /// the bounded wait returns promptly (never at the 30 s child lifetime),
    /// the child is gone afterwards, and both pipes reached EOF.
    #[test]
    fn setup_child_timeout_is_bounded_and_kills_the_child() {
        let mut child = spawn_setup_child(&mut stall_command()).expect("spawn");
        // Read only by the Unix probe below; gating the binding keeps the
        // Windows build warning-free under `-D warnings`.
        #[cfg(not(windows))]
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        let result = wait_setup_child(&mut child, deadline, &AtomicBool::new(false));
        let elapsed = started.elapsed();
        let (failure, output) = result.expect_err("the stalled child must time out");
        assert_eq!(failure, SetupChildFailure::TimedOut);
        assert!(
            elapsed.as_millis() < 10_000,
            "the bounded wait returned in {elapsed:?} (the child stalls for 30 s)"
        );
        assert!(output.drained, "a killed child must close its pipes");
        // Killed and reaped: on Unix the pid must be gone (a live or zombie
        // pid would still answer `kill -0`).
        #[cfg(not(windows))]
        {
            let probe = Command::new("kill").args(["-0", &pid.to_string()]).output();
            let probe = probe.expect("kill -0");
            assert_eq!(
                probe.status.code(),
                Some(1),
                "setup child {pid} survived the bounded wait"
            );
        }
    }

    /// A run interrupt during setup kills the child promptly: the bounded
    /// wait ends `Interrupted` long before the 30 s child lifetime.
    #[test]
    fn setup_child_interrupt_is_bounded_and_kills_the_child() {
        let mut child = spawn_setup_child(&mut stall_command()).expect("spawn");
        let interrupted = std::sync::Arc::new(AtomicBool::new(false));
        let flipper = interrupted.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flipper.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(60);
        let result = wait_setup_child(&mut child, deadline, &interrupted);
        let elapsed = started.elapsed();
        let (failure, output) = result.expect_err("the interrupt must stop the wait");
        assert_eq!(failure, SetupChildFailure::Interrupted);
        assert!(
            elapsed.as_millis() < 10_000,
            "the interrupted wait returned in {elapsed:?}"
        );
        assert!(output.drained, "an interrupted child must close its pipes");
    }

    /// A child that fills the stdout pipe must not deadlock the wait (the
    /// pipes are drained), and the captured diagnostic is bounded to the
    /// final `MAX_SETUP_DIAGNOSTIC_BYTES` tail of the stream.
    #[test]
    fn setup_child_drains_full_pipes_and_keeps_the_tail() {
        let dir = temp_dir_for("setup-drain");
        let filler = dir.join("filler.bin");
        let cap = MAX_SETUP_DIAGNOSTIC_BYTES as usize;
        let pattern: Vec<u8> = (0..(cap * 2 + 4096))
            .map(|i| b"abcdefghijklmnopqrstuvwxyz"[i % 26])
            .collect();
        std::fs::write(&filler, &pattern).unwrap();
        let mut child = spawn_setup_child(&mut file_print_command(&filler)).expect("spawn");
        let result = wait_setup_child(
            &mut child,
            Instant::now() + Duration::from_secs(30),
            &AtomicBool::new(false),
        );
        let done = result.expect("drained pipes must not deadlock the wait");
        assert!(done.status.success());
        assert!(done.output.drained, "a finished child must close its pipes");
        assert_eq!(
            done.output.stdout.len(),
            cap,
            "the capture must be exactly the bounded tail"
        );
        assert_eq!(
            done.output.stdout.as_slice(),
            &pattern[pattern.len() - cap..],
            "the kept bytes must be the tail of the stream"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The success path returns the child's status and full (small) output.
    #[test]
    fn setup_child_success_captures_status_and_output() {
        let dir = temp_dir_for("setup-success");
        let small = dir.join("small.txt");
        let content = b"setup ok";
        std::fs::write(&small, content).unwrap();
        let mut child = spawn_setup_child(&mut file_print_command(&small)).expect("spawn");
        let done = wait_setup_child(
            &mut child,
            Instant::now() + Duration::from_secs(30),
            &AtomicBool::new(false),
        )
        .expect("a quick exit must succeed");
        assert!(done.status.success());
        assert!(done.output.drained);
        assert_eq!(done.output.stdout.as_slice(), content);
        assert!(done.output.stderr.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Polls `ready` until it holds or `timeout` elapses: the readiness
    /// handshake the setup fixtures use instead of any fixed sleep.
    fn wait_until(ready: impl Fn() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if ready() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Fixture scripts exit immediately, doing nothing, under this variable.
    /// It lets `write_fixture` confirm a script is actually executable before
    /// a test starts timing anything (a parallel test binary forks on other
    /// threads, and a forked child can briefly inherit a just-written script's
    /// write handle, which makes the next exec fail with ETXTBSY).
    const FIXTURE_PROBE_ENV: &str = "REPOISE_TEST_FIXTURE_PROBE";

    /// Writes one fixture as a directly executable script. Every platform's
    /// quoting and stdin quirks stay inside the script *file*: the tests spawn
    /// the fixture itself, never a shell with an inline command line (`cmd /c`
    /// mangles JSON, `timeout.exe` refuses redirected stdin, and PowerShell is
    /// neither guaranteed fast nor guaranteed present).
    fn write_fixture(dir: &Path, name: &str, unix_body: &str, windows_body: &str) -> PathBuf {
        #[cfg(windows)]
        let (path, body) = {
            const PROBE: &str = "if \"%REPOISE_TEST_FIXTURE_PROBE%\"==\"1\" exit /b 0\r\n";
            (
                dir.join(format!("{name}.bat")),
                format!("@echo off\r\n{PROBE}{windows_body}"),
            )
        };
        #[cfg(not(windows))]
        let (path, body) = {
            const PROBE: &str = "if [ \"$REPOISE_TEST_FIXTURE_PROBE\" = 1 ]; then exit 0; fi\n";
            (dir.join(name), format!("#!/bin/sh\n{PROBE}{unix_body}"))
        };
        // Each platform reads only its own body.
        let _ = (unix_body, windows_body);
        fs::write(&path, body).expect("fixture written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("fixture +x");
        }
        // Prove the fixture is executable before the caller starts measuring,
        // with no side effects (the probe exits at the guard above).
        for attempt in 0..50 {
            let spawned = Command::new(&path)
                .env(FIXTURE_PROBE_ENV, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|mut probe| {
                    let _ = probe.wait();
                });
            if spawned.is_ok() {
                return path;
            }
            if attempt == 49 {
                panic!("fixture {name} never became executable");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        path
    }

    /// The bounded heartbeat descendant: it appends a tick to `marker.txt`
    /// (and echoes to stdout) once a second. The interval is a whole second
    /// because that is all POSIX `sleep` accepts (macOS has no fractional
    /// seconds), and it stays well inside the no-growth window. The tick count
    /// is bounded so a survivor cannot outlive the test run: on Unix the group
    /// kill takes it, and on Windows the kill only reaches it while the setup
    /// child is still a live process, so the Windows fixture is short enough to
    /// expire by itself while still outliving the drain grace.
    fn heartbeat_fixture(dir: &Path) -> PathBuf {
        heartbeat_fixture_ticks(dir, 60, 10, "tick")
    }

    /// The heartbeat descendant: one marker tick and one stdout line per second,
    /// for at most `unix_ticks` (sh) / `windows_ticks` (cmd) ticks. The lifetime
    /// is part of the fixture contract: the cancel/timeout cases need a heartbeat
    /// that would outlive the kill unless the kill works, and the success case
    /// needs one that ends by itself so a documented containment gap cannot
    /// become a leaked process in the suite.
    fn heartbeat_fixture_ticks(
        dir: &Path,
        unix_ticks: u32,
        windows_ticks: u32,
        name: &str,
    ) -> PathBuf {
        let marker = dir.join("marker.txt");
        write_fixture(
            dir,
            name,
            &format!(
                "i=0\nwhile [ \"$i\" -lt {unix_ticks} ]; do printf 'tick\\n' >> '{marker}'; \
                 printf 'tick\\n'; i=$((i+1)); sleep 1; done\n",
                marker = marker.display()
            ),
            &format!(
                "set /a n=0\r\n:loop\r\nset /a n+=1\r\nif %n% gtr {windows_ticks} exit /b 0\r\n\
                 >>\"%~dp0marker.txt\" echo tick\r\necho tick\r\nping -n 2 127.0.0.1 >nul\r\ngoto loop\r\n"
            ),
        )
    }

    /// A setup child that never exits and leaves a **descendant** running: it
    /// records readiness, launches the bounded heartbeat in the background (so
    /// inherits the child's stdout pipe), then stalls for 30 s.
    fn stalled_with_heartbeat_fixture(dir: &Path) -> PathBuf {
        let heartbeat = heartbeat_fixture(dir);
        write_fixture(
            dir,
            "stalled-with-heartbeat",
            &format!(
                ": > '{}'/ready.txt\n'{}' & echo $! > '{}'/heartbeat.pid\n\
                 echo setup-child-ready\nsleep 30\n",
                dir.display(),
                heartbeat.display(),
                dir.display()
            ),
            "type nul > \"%~dp0ready.txt\"\r\nstart \"\" /b cmd /c \"%~dp0tick.bat\"\r\n\
             echo setup-child-ready\r\nping -n 31 127.0.0.1 >nul\r\n",
        )
    }

    /// A setup child that *finishes* while a descendant keeps its pipes open for
    /// a few more seconds. The descendant is deliberately short-lived: nothing
    /// terminates it (see `kill_setup_tree`), so the fixture has to end by itself.
    ///
    /// Its last statement touches `exiting.txt` so the test can time the drain
    /// from the child's exit instead of from the spawn: how long `sh`/`cmd` takes
    /// to reach that last statement varies by seconds across runners and would
    /// otherwise dominate the measurement. It leaves no `ping`/`sleep` in the
    /// measured path at all.
    fn finishes_with_heartbeat_fixture(dir: &Path) -> PathBuf {
        let heartbeat = heartbeat_fixture_ticks(
            dir,
            SUCCESS_LINGERING_TICKS,
            SUCCESS_LINGERING_TICKS,
            "tickshort",
        );
        write_fixture(
            dir,
            "finishes-with-heartbeat",
            &format!(
                "'{}' & echo setup-child-ready\n: > '{}/exiting.txt'\n",
                heartbeat.display(),
                dir.display()
            ),
            "start \"\" /b cmd /c \"%~dp0tickshort.bat\"\r\necho setup-child-ready\r\n\
             type nul > \"%~dp0exiting.txt\"\r\n",
        )
    }

    /// Bytes written by the heartbeat descendant so far (0 before its tick).
    fn heartbeat_ticks(dir: &Path) -> u64 {
        fs::metadata(dir.join("marker.txt"))
            .map(|meta| meta.len())
            .unwrap_or(0)
    }

    /// The heartbeat descendant's recorded pid (its fixture writes it).
    #[cfg(unix)]
    fn heartbeat_pid(dir: &Path) -> u32 {
        fs::read_to_string(dir.join("heartbeat.pid"))
            .expect("the fixture records the heartbeat pid")
            .trim()
            .parse()
            .expect("a numeric heartbeat pid")
    }

    /// Whether `pid` is gone. Test-only probe (the kill path itself signals
    /// directly, with no helper binary); a live or zombie pid answers `kill -0`.
    #[cfg(unix)]
    fn process_gone(pid: u32) -> bool {
        wait_until(
            || {
                Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .output()
                    .map(|probe| !probe.status.success())
                    .unwrap_or(false)
            },
            Duration::from_secs(5),
        )
    }

    /// A descendant that outlives the setup child must not survive the bounded
    /// kill: the whole process tree is terminated, every inherited pipe closes
    /// (the capture reaches EOF), and the heartbeat stops ticking.
    #[test]
    fn setup_child_timeout_terminates_the_whole_process_tree() {
        let dir = temp_dir_for("setup-tree-timeout");
        let fixture = stalled_with_heartbeat_fixture(&dir);
        let mut child = spawn_setup_child(&mut Command::new(&fixture)).expect("spawn");
        assert!(
            wait_until(|| heartbeat_ticks(&dir) > 0, Duration::from_secs(20)),
            "the heartbeat descendant never started"
        );
        #[cfg(unix)]
        let heartbeat = heartbeat_pid(&dir);
        let started = Instant::now();
        let result = wait_setup_child(
            &mut child,
            started + Duration::from_millis(1_500),
            &AtomicBool::new(false),
        );
        let elapsed = started.elapsed();
        let (failure, output) =
            result.expect_err("a stalled child with a live descendant must hit the bound");
        assert_eq!(failure, SetupChildFailure::TimedOut);
        assert!(
            elapsed < Duration::from_secs(10),
            "the bound must be enforced promptly (returned in {elapsed:?})"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("setup-child-ready"),
            "the child must have done real work before it stalled: {output:?}"
        );
        assert!(
            output.drained,
            "a terminated tree must close every inherited pipe: {output:?}"
        );
        let ticks = heartbeat_ticks(&dir);
        std::thread::sleep(Duration::from_millis(2_500));
        assert_eq!(
            heartbeat_ticks(&dir),
            ticks,
            "the heartbeat descendant outlived the setup kill"
        );
        #[cfg(unix)]
        assert!(
            process_gone(heartbeat),
            "descendant {heartbeat} survived the process-group kill"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// An interrupt that lands while a descendant is running takes the whole
    /// tree, not just the direct child, and returns promptly.
    #[test]
    fn setup_child_interrupt_terminates_the_whole_process_tree() {
        let dir = temp_dir_for("setup-tree-interrupt");
        let fixture = stalled_with_heartbeat_fixture(&dir);
        let mut child = spawn_setup_child(&mut Command::new(&fixture)).expect("spawn");
        assert!(
            wait_until(|| heartbeat_ticks(&dir) > 0, Duration::from_secs(20)),
            "the heartbeat descendant never started"
        );
        #[cfg(unix)]
        let heartbeat = heartbeat_pid(&dir);
        // The cancel already landed during setup: the very next poll ends the
        // wait and terminates the tree.
        let interrupted = AtomicBool::new(true);
        let started = Instant::now();
        let result = wait_setup_child(&mut child, started + Duration::from_secs(60), &interrupted);
        let elapsed = started.elapsed();
        let (failure, output) = result.expect_err("the interrupt must stop the wait");
        assert_eq!(failure, SetupChildFailure::Interrupted);
        assert!(
            elapsed < Duration::from_secs(10),
            "the interrupt must be honoured promptly (returned in {elapsed:?})"
        );
        assert!(
            output.drained,
            "a terminated tree must close every inherited pipe: {output:?}"
        );
        let ticks = heartbeat_ticks(&dir);
        std::thread::sleep(Duration::from_millis(2_500));
        assert_eq!(
            heartbeat_ticks(&dir),
            ticks,
            "the heartbeat descendant outlived the interrupt kill"
        );
        #[cfg(unix)]
        assert!(
            process_gone(heartbeat),
            "descendant {heartbeat} survived the process-group kill"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Seconds a lingering descendant keeps ticking after a successful build;
    /// comfortably longer than `SETUP_SUCCESS_DRAIN` and self-terminating.
    const SUCCESS_LINGERING_TICKS: u32 = 6;

    /// A setup child that finishes while a descendant still holds its pipes must
    /// not decide when the capture ends: the wait returns on the success grace
    /// and the capture admits what it could not read.
    ///
    /// Nothing terminates that descendant, **on either platform**: the direct
    /// child is already reaped, so its Unix process group is no longer provably
    /// ours (signalling it would mean betting on an unrecycled pid) and Windows'
    /// `taskkill /T` could not find the tree at all. So the guarantee is the same
    /// everywhere — a prompt return bounded by `SETUP_SUCCESS_DRAIN`, a partial
    /// capture labelled truncated, and a descendant that ends with its own
    /// bounded lifetime — and the fixture is built to that contract so a
    /// documented containment gap cannot turn into a leaked process.
    ///
    /// The drain is timed from the child's own last statement (the fixture's
    /// `exiting.txt`), not from before the fixture started: measured from the
    /// spawn, `elapsed` mostly measures how fast this runner starts `sh`/`cmd`,
    /// which differs by seconds between Linux, macOS and Windows CI and says
    /// nothing about the wait under test. A 3 s budget timed that way measured
    /// 3.05 s on windows-2025 for reasons unrelated to the drain.
    #[test]
    fn setup_child_success_does_not_wait_for_a_lingering_descendant() {
        let dir = temp_dir_for("setup-tree-success");
        let fixture = finishes_with_heartbeat_fixture(&dir);
        let mut child = spawn_setup_child(&mut Command::new(&fixture)).expect("spawn");
        let exiting = dir.join("exiting.txt");
        assert!(
            wait_until(|| exiting.is_file(), Duration::from_secs(20)),
            "the setup child never reached its own exit"
        );
        let started = Instant::now();
        let result = wait_setup_child(
            &mut child,
            Instant::now() + Duration::from_secs(60),
            &AtomicBool::new(false),
        );
        let drain = started.elapsed();
        let done = result.expect("a finished child is a success");
        assert!(done.status.success());
        assert!(
            String::from_utf8_lossy(&done.output.stdout).contains("setup-child-ready"),
            "the child's own output is still captured"
        );
        assert!(
            drain < SETUP_SUCCESS_DRAIN + Duration::from_millis(1_500),
            "measured from the child's exit, the success drain must stay near \
             `SETUP_SUCCESS_DRAIN` and never grow towards the failure grace \
             (returned in {drain:?})"
        );
        assert!(
            !done.output.drained,
            "the descendant holds the pipes here, so the capture must be reported \
             partial (captured {} bytes)",
            done.output.stdout.len()
        );
        assert!(
            done.output.diagnostic().contains("truncated"),
            "a partial capture must be recorded as partial"
        );
        // Containment, not termination: the survivor must stop with its own
        // bounded lifetime, never with the trial.
        let mut plateau = false;
        let mut previous = heartbeat_ticks(&dir);
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1_500));
            let now = heartbeat_ticks(&dir);
            if now == previous {
                plateau = true;
                break;
            }
            previous = now;
        }
        assert!(
            plateau,
            "the lingering descendant never stopped ticking ({} bytes so far)",
            heartbeat_ticks(&dir)
        );
        assert!(
            heartbeat_ticks(&dir) < u64::from(SUCCESS_LINGERING_TICKS) * 16,
            "the fixture is bounded, so a much larger marker means the descendant \
             outlived its own lifetime ({} bytes)",
            heartbeat_ticks(&dir)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pipe holder that *escapes* the process group must still not unbound
    /// the setup wait: the capture is taken at the drain grace and marked
    /// truncated instead of joining a reader that cannot finish. This is what
    /// keeps the setup bound independent of the kill's effectiveness.
    ///
    /// Linux-only: the fixture escapes with `setsid`, and it is skipped when
    /// the tool is unavailable rather than failing on an environment detail.
    /// The escaping holder is always killed by the test.
    #[cfg(target_os = "linux")]
    #[test]
    fn setup_child_capture_stays_bounded_when_a_pipe_holder_escapes_the_tree() {
        let dir = temp_dir_for("setup-escaped-pipe");
        let escaped_pid = dir.join("escaped.pid");
        let holder = write_fixture(
            &dir,
            "escape",
            &format!(
                "setsid --fork sh -c 'echo $$ > \"{pid}\"; printf hold; exec sleep 20' &\n\
                 sleep 30\n",
                pid = escaped_pid.display()
            ),
            "remark\r\n",
        );
        let mut child = spawn_setup_child(&mut Command::new(&holder)).expect("spawn");
        let direct_child = child.id();
        let recorded = wait_until(
            || fs::metadata(&escaped_pid).is_ok(),
            Duration::from_secs(10),
        );
        if !recorded {
            eprintln!("skip: `setsid --fork` is unavailable, no pipe holder could escape");
            force_kill_setup_child(&mut child);
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let escaped: u32 = fs::read_to_string(&escaped_pid)
            .expect("escaped pid")
            .trim()
            .parse()
            .expect("a numeric pid");
        assert_ne!(
            escaped, direct_child,
            "the fixture must record the escaped holder's own pid, not the setup child's"
        );
        let started = Instant::now();
        let result = wait_setup_child(
            &mut child,
            started + Duration::from_millis(500),
            &AtomicBool::new(false),
        );
        let elapsed = started.elapsed();
        let (failure, output) = result.expect_err("the stalled child must hit the bound");
        assert_eq!(failure, SetupChildFailure::TimedOut);
        assert!(
            !output.drained,
            "an escaped pipe holder keeps the stream open: {output:?}"
        );
        assert!(
            elapsed < SETUP_DRAIN_GRACE + Duration::from_millis(500) + Duration::from_secs(3),
            "the wait must stop at the drain grace, not at the holder's lifetime \
             (returned in {elapsed:?})"
        );
        let diagnostic = output.diagnostic();
        assert!(
            diagnostic.contains("truncated"),
            "a partial capture must say so: {diagnostic}"
        );
        // Leave nothing behind: the escaped holder is outside every tree the
        // coordinator owns, so the test reaps it itself.
        let _ = Command::new("kill")
            .args(["-KILL", &escaped.to_string()])
            .output();
        assert!(process_gone(escaped), "escaped holder {escaped} leaked");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Known secret values are removed from captured setup diagnostics
    /// (empty values are ignored, other text is untouched).
    #[test]
    fn redact_secret_values_replaces_known_values_only() {
        let text = "error calling provider with key sk-test-secret-1 then again sk-test-secret-1";
        let redacted = redact_secret_values(text, &["sk-test-secret-1".to_string(), String::new()]);
        assert_eq!(
            redacted,
            "error calling provider with key [REDACTED] then again [REDACTED]"
        );
        assert_eq!(redact_secret_values("plain text", &[]), "plain text");
    }

    // --- Bounded, cancellable setup through `run_trial` -------------------

    /// A committed one-file git repository, as the trial runner's frozen
    /// snapshot source; returns its revision. Configuration is isolated so a
    /// developer's global git config can't change the fixture.
    fn make_git_repo(root: &Path) -> String {
        let empty_config = root.join("empty-gitconfig");
        fs::write(&empty_config, "").expect("empty git config");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &empty_config)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "bench-test@example.com"]);
        git(&["config", "user.name", "bench-test"]);
        fs::write(root.join("README.md"), "hello\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "initial"]);
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_config)
            .output()
            .expect("git rev-parse");
        assert!(head.status.success());
        String::from_utf8_lossy(&head.stdout).trim().to_string()
    }

    /// A one-task, one-condition suite. `retrieval_mode` decides whether setup
    /// builds a trial index at all; `setup_wall_ms` is the setup bound under
    /// test. The task declares a deterministic evaluator, so a grading record
    /// can only be `fail` or censored — never merely "no evaluator".
    fn test_suite(root: &Path, retrieval_mode: &str, setup_wall_ms: Option<u64>) -> Suite {
        let mut value = serde_json::json!({
            "id": "exp-setup-test",
            "root": root.to_string_lossy().into_owned(),
            "tasks": [{
                "id": "task-a",
                "prompt": "do it",
                "evaluator": {
                    "method": "deterministic",
                    "checks": [{ "id": "c1", "type": "containsAll", "values": ["never"] }]
                }
            }],
            "conditions": [{
                "id": "cond",
                "retrievalMode": retrieval_mode,
                "searchMode": if retrieval_mode == "repoise" { Some("lexical") } else { None }
            }],
            "adapter": { "executable": "node" },
            "profile": { "harness": { "name": "fake" } }
        });
        if let Some(ms) = setup_wall_ms {
            value["limits"]["setupWallClockMs"] = serde_json::json!(ms);
        }
        let suite: Suite = serde_json::from_value(value).expect("valid test suite");
        suite.validate().expect("validated test suite");
        suite
    }

    /// A `StatusView` that the code under test never reads: the setup-failure
    /// path records the trial before anything consults preflight status.
    fn unused_status_view(root: &Path) -> crate::status::StatusView {
        crate::status::StatusView {
            version: "test".into(),
            config: crate::status::StatusConfig {
                file: None,
                problems: vec![],
            },
            scope: crate::status::StatusScope {
                adapter: "git".into(),
                root: root.to_path_buf(),
                mode: "committed".into(),
                repo_id: "test-repo".into(),
                worktree_id: "test-worktree".into(),
                remote_identity: None,
            },
            snapshot: crate::status::StatusSnapshot {
                snapshot_id: "test-snapshot".into(),
                revision: None,
                branch: None,
                mode: "committed".into(),
                manifest_hash: "test-manifest".into(),
                dirty_digest: None,
                dirty_count: 0,
            },
            index: None,
            history_lane: None,
            freshness: crate::status::StatusFreshness {
                status: "fresh".into(),
                reasons: vec![],
                snapshot_id: "test-snapshot".into(),
                branch: None,
                dirty_count: 0,
            },
            cache: crate::status::StatusCache {
                root: root.to_path_buf(),
                db_path: root.join("db"),
                db_bytes: 0,
                wal_bytes: 0,
            },
            owner: None,
            writer: crate::status::WriterStatus {
                lock_held: false,
                state: "free".into(),
            },
            sharing: crate::shared::SharingInfo {
                state: "unavailable".into(),
                family_id: None,
                store: None,
                note: None,
            },
            last_error: None,
        }
    }

    /// A coordinator for one fake-adapter trial: everything points at `tmp`,
    /// and `self_exe` is a fixture script standing in for `repoise index`.
    fn test_run_context(
        tmp: &Path,
        repo: &Path,
        revision: &str,
        self_exe: &Path,
        suite: Suite,
    ) -> RunContext {
        use crate::bench::preflight::{BridgeSource, Guidance};
        RunContext {
            self_exe: self_exe.to_path_buf(),
            layout: Layout::create(&tmp.join("out"), "exp-setup-test").expect("layout"),
            preflight: Preflight {
                root: repo.to_path_buf(),
                remote_identity: None,
                snapshot_kind: "commit".into(),
                revision_sha: revision.to_string(),
                patch_file: None,
                patch_hash: None,
                node: tmp.join("node"),
                node_version: "test".into(),
                bridge: tmp.join("bridge"),
                bridge_source: BridgeSource::Override,
                runner: tmp.join("adapter"),
                adapter_env_names: vec![],
                credential_names: vec![],
                embedding_endpoint_env: None,
                embedding_api_key_env: None,
                status: unused_status_view(repo),
                config_hash: None,
                guidance: Guidance {
                    overlay_present: false,
                    template_version: None,
                    agents_md_hash: None,
                },
                warnings: vec![],
            },
            suite,
            keep_workspaces: false,
            adapter_env: vec![],
            json: true,
        }
    }

    /// The first slot of the frozen plan (the suite has one task, one
    /// condition and one repetition), so the recorded facts line up with the
    /// plan the scheduler would have walked.
    fn first_trial(ctx: &RunContext) -> Trial {
        let plan = crate::bench::plan::TrialPlan::new(&ctx.suite);
        let mut trials = plan.trials(&ctx.suite);
        assert_eq!(trials.len(), 1, "the test suite has exactly one slot");
        trials.remove(0)
    }

    /// A stand-in for the coordinator's own executable: `repoise index
    /// <workspace> --json` prints its JSON result on stdout, taken from a file
    /// so no shell quoting is involved anywhere. When `spawned_marker` is
    /// given, the fixture first records that it actually ran.
    fn index_json_exec(dir: &Path, name: &str, spawned_marker: Option<&Path>) -> PathBuf {
        const INDEX_JSON: &str = concat!(
            "{\"generation_id\": 7, \"manifest_hash\": \"mh\", \"vectors_total\": 3, ",
            "\"embedding\": {\"pending\": 0, \"failed\": 0}}"
        );
        let payload = dir.join("index.json");
        fs::write(&payload, INDEX_JSON).expect("index json");
        let mut unix_body = String::new();
        let mut windows_body = String::new();
        if let Some(marker) = spawned_marker {
            unix_body.push_str(&format!("printf x > '{}'\n", marker.display()));
            windows_body.push_str(&format!("type nul > \"{}\"\r\n", marker.display()));
        }
        unix_body.push_str(&format!("cat '{}'\n", payload.display()));
        windows_body.push_str("type \"%~dp0index.json\"\r\n");
        write_fixture(dir, name, &unix_body, &windows_body)
    }

    /// The trial record the report is built from.
    fn trial_record(ctx: &RunContext, trial: &Trial) -> Value {
        artifacts::read_json(&ctx.layout.trial_dir(&trial.trial_id).join("trial.json"))
            .expect("trial record")
    }

    fn trial_grading(ctx: &RunContext, trial: &Trial) -> Value {
        artifacts::read_json(&ctx.layout.trial_dir(&trial.trial_id).join("grading.json"))
            .expect("grading record")
    }

    /// A setup timeout is a per-trial `infra_error` with a stable reason, the
    /// agent is never launched, setup time is never charged to the agent
    /// interval, the grading record stays censored, and the trial workspace is
    /// cleaned up (which releases the scope lock the killed child held).
    #[test]
    fn run_trial_setup_timeout_never_launches_the_agent() {
        let tmp = temp_dir_for("trial-setup-timeout");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let revision = make_git_repo(&repo);
        let self_exe = write_fixture(
            &tmp,
            "stalled-index",
            "sleep 30\n",
            "ping -n 31 127.0.0.1 >nul\r\n",
        );
        let ctx = test_run_context(
            &tmp,
            &repo,
            &revision,
            &self_exe,
            test_suite(&repo, "repoise", Some(800)),
        );
        let trial = first_trial(&ctx);
        let started = Instant::now();
        let outcome = ctx
            .run_trial(&trial, 0, &AtomicBool::new(false))
            .expect("the trial is recorded");
        let elapsed = started.elapsed();
        assert_eq!(outcome.status, "infra_error");
        assert_eq!(outcome.reason.as_deref(), Some("setup_timeout"));
        assert!(
            elapsed < Duration::from_secs(20),
            "a stalled setup must not hold the trial (took {elapsed:?})"
        );

        let record = trial_record(&ctx, &trial);
        assert_eq!(record["status"], "infra_error");
        assert_eq!(record["reason"], "setup_timeout");
        // Setup keeps its own time and never charges the agent interval.
        assert!(record["timings"]["setupMs"].as_u64().unwrap() >= 800);
        assert_eq!(record["timings"]["agentMs"], Value::Null);
        // The index never published anything, and no answer was graded.
        assert_eq!(record["setup"]["indexMs"], Value::Null);
        assert_eq!(record["completeness"], "partial");
        assert_eq!(trial_grading(&ctx, &trial)["status"], "not_graded");
        // No agent process was ever started for this trial, and the workspace
        // the trial owned is gone.
        assert!(!ctx.layout.adapter_dir(&trial.trial_id).exists());
        assert!(!ctx.layout.workspace_path(&trial.trial_id).exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    /// An interrupt that lands during setup cancels the setup child and
    /// records the trial with the setup reason: no agent process, `agentMs`
    /// null, workspace cleaned up, run still interruptible (exit 4 path).
    #[test]
    fn run_trial_interrupt_during_setup_never_launches_the_agent() {
        let tmp = temp_dir_for("trial-setup-interrupt");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let revision = make_git_repo(&repo);
        let self_exe = write_fixture(
            &tmp,
            "stalled-index",
            "sleep 30\n",
            "ping -n 31 127.0.0.1 >nul\r\n",
        );
        let ctx = test_run_context(
            &tmp,
            &repo,
            &revision,
            &self_exe,
            test_suite(&repo, "repoise", None),
        );
        let trial = first_trial(&ctx);
        let interrupted = AtomicBool::new(true);
        let started = Instant::now();
        let outcome = ctx
            .run_trial(&trial, 0, &interrupted)
            .expect("the trial is recorded");
        assert_eq!(outcome.status, "infra_error");
        assert_eq!(outcome.reason.as_deref(), Some("setup_interrupted"));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "an interrupt that already landed must not wait for setup ({:?})",
            started.elapsed()
        );
        let record = trial_record(&ctx, &trial);
        assert_eq!(record["reason"], "setup_interrupted");
        assert_eq!(record["timings"]["agentMs"], Value::Null);
        // Nothing of the agent phase exists: no bridge directory, no
        // workspace, and no grading of an answer that never happened.
        assert!(!ctx.layout.adapter_dir(&trial.trial_id).exists());
        assert!(!ctx.layout.workspace_path(&trial.trial_id).exists());
        assert_eq!(trial_grading(&ctx, &trial)["status"], "not_graded");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A pre-set interrupt is never answered with new setup work either: the
    /// fixture records that it ran, and the marker must not exist.
    #[test]
    fn run_trial_interrupt_before_setup_launches_no_setup_child() {
        let tmp = temp_dir_for("trial-pre-setup-interrupt");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let revision = make_git_repo(&repo);
        let self_exe = index_json_exec(&tmp, "fake-index", Some(&tmp.join("SPAWNED")));
        let ctx = test_run_context(
            &tmp,
            &repo,
            &revision,
            &self_exe,
            test_suite(&repo, "repoise", None),
        );
        let trial = first_trial(&ctx);
        let outcome = ctx
            .run_trial(&trial, 0, &AtomicBool::new(true))
            .expect("the trial is recorded");
        assert_eq!(outcome.reason.as_deref(), Some("setup_interrupted"));
        let record = trial_record(&ctx, &trial);
        // Asserted on the written report, not only on the returned outcome.
        assert_eq!(record["reason"], "setup_interrupted");
        assert!(
            record["errors"][0]
                .as_str()
                .unwrap_or_default()
                .contains("no setup child was launched"),
            "the record must say no setup work started: {record}"
        );
        assert!(
            !tmp.join("SPAWNED").exists(),
            "a pre-set interrupt must not start setup work at all"
        );
        assert!(!ctx.layout.adapter_dir(&trial.trial_id).exists());
        assert!(!ctx.layout.workspace_path(&trial.trial_id).exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    /// An interrupt that arrives after a successful setup is caught by the
    /// pre-agent re-check: the trial keeps the `interrupted` reason (never an
    /// agent outcome) and no bridge is started.
    #[test]
    fn run_trial_interrupt_after_setup_starts_no_agent() {
        let tmp = temp_dir_for("trial-post-setup-interrupt");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let revision = make_git_repo(&repo);
        // A baseline condition does no index work, so the re-check is the
        // guard under test rather than the setup child.
        let self_exe = index_json_exec(&tmp, "fake-index", None);
        let ctx = test_run_context(
            &tmp,
            &repo,
            &revision,
            &self_exe,
            test_suite(&repo, "baseline", None),
        );
        let trial = first_trial(&ctx);
        let outcome = ctx
            .run_trial(&trial, 0, &AtomicBool::new(true))
            .expect("the trial is recorded");
        assert_eq!(outcome.status, "infra_error");
        assert_eq!(outcome.reason.as_deref(), Some("interrupted"));
        let record = trial_record(&ctx, &trial);
        assert_eq!(record["reason"], "interrupted");
        assert_eq!(record["timings"]["agentMs"], Value::Null);
        assert!(!ctx.layout.adapter_dir(&trial.trial_id).exists());
        assert!(!ctx.layout.workspace_path(&trial.trial_id).exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A successful setup still parses and records the index result, so the
    /// bounded path is exercised on its success side too: setup keeps its own
    /// time, charges nothing to the agent interval, and the trial fails later
    /// (the fake bridge cannot start) instead of in setup.
    #[test]
    fn run_trial_successful_setup_records_index_facts() {
        let tmp = temp_dir_for("trial-setup-success");
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let revision = make_git_repo(&repo);
        let self_exe = index_json_exec(&tmp, "fake-index", None);
        let ctx = test_run_context(
            &tmp,
            &repo,
            &revision,
            &self_exe,
            test_suite(&repo, "repoise", None),
        );
        let trial = first_trial(&ctx);
        let outcome = ctx
            .run_trial(&trial, 0, &AtomicBool::new(false))
            .expect("the trial is recorded");
        assert_eq!(outcome.status, "infra_error");
        assert!(
            !matches!(
                outcome.reason.as_deref(),
                Some("setup_timeout") | Some("setup_interrupted") | Some("index_build_failed")
            ),
            "setup must succeed (the fake bridge fails later), got {status}: {reason:?}",
            status = outcome.status,
            reason = outcome.reason
        );
        let record = trial_record(&ctx, &trial);
        assert_eq!(record["status"], "infra_error");
        assert_eq!(record["setup"]["indexGeneration"], 7);
        assert_eq!(record["setup"]["indexManifestHash"], "mh");
        assert_eq!(record["setup"]["vectors"], 3);
        assert!(record["setup"]["indexMs"].as_u64().is_some());
        assert!(record["timings"]["setupMs"].as_u64().is_some());
        assert_eq!(record["timings"]["agentMs"], Value::Null);
        let _ = fs::remove_dir_all(&tmp);
    }
}
