//! `runway undeploy`: remove what `deploy` created for a stage, keep data.
//!
//! Stateless: what may be deleted is decided from live ownership markers.
//! - The Cloud Run service is deleted only if its runway labels match the app
//!   and stage (its revisions, tag bindings and IAP/invoker policy go with it).
//! - The runtime service account is deleted only if runway created it for
//!   this app and stage (description marker) and no other service in the
//!   region runs as it; its grants are revoked first.
//! - Never deleted: buckets (data), enabled APIs, build infrastructure shared
//!   by stages (repository, source bucket, build service account), accounts
//!   and grants that runway did not create, tag keys/values. Images are only
//!   deleted with `--delete-images`.

use crate::build_client;
use crate::cli::{Context, UndeployArgs};
use crate::commands::{connect, load};
use crate::config::{Artifact, Deployment, Overrides, Resolved};
use crate::deploy::check_ownership;
use crate::error::{Error, ErrorKind, Result};
use crate::gcp::{api_error, is_not_found};
use crate::output::{OutputFormat, Progress, print_json};
use crate::provision::{Provisioner, StepOutcome, has_sa_marker};
use crate::retry::with_retry;
use google_cloud_gax::error::rpc::Code;
use google_cloud_lro::Poller;
use google_cloud_run_v2::client::{Jobs, Services};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Delete,
    Revoke,
    Keep,
    /// Already gone.
    Absent,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub action: Action,
    pub resource: String,
    pub reason: String,
    /// Filled in after execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

fn item(action: Action, resource: impl Into<String>, reason: impl Into<String>) -> Item {
    Item {
        action,
        resource: resource.into(),
        reason: reason.into(),
        outcome: None,
    }
}

#[derive(Serialize)]
struct Report {
    service: String,
    executed: bool,
    items: Vec<Item>,
}

/// Other services and jobs in the region that run as `email` (those being
/// removed, `removing`, aside).
/// Live jobs count even when runway.yaml lists none (a job removed from it
/// may still run as the account). Jobs that cannot be listed keep it too.
async fn services_using(
    run: &Services,
    jobs: &Jobs,
    d: &Deployment,
    email: &str,
    removing: &[String],
) -> Result<Vec<String>> {
    let mut users = Vec::new();
    let mut token = String::new();
    loop {
        let resp = match jobs
            .list_jobs()
            .set_parent(d.parent())
            .set_page_token(token.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) if crate::gcp::status_code(&e) == Some(Code::PermissionDenied) => {
                users.push("jobs runway cannot list (run.jobs.list denied)".into());
                break;
            }
            Err(e) => return Err(api_error(e, "listing Cloud Run jobs")),
        };
        for j in resp.jobs {
            let sa = j
                .template
                .as_ref()
                .and_then(|t| t.template.as_ref())
                .map(|t| t.service_account.as_str())
                .unwrap_or("");
            if !removing.contains(&j.name) && sa.eq_ignore_ascii_case(email) {
                users.push(format!(
                    "job {}",
                    j.name.rsplit('/').next().unwrap_or(&j.name)
                ));
            }
        }
        if resp.next_page_token.is_empty() {
            break;
        }
        token = resp.next_page_token;
    }
    let mut token = String::new();
    loop {
        let resp = run
            .list_services()
            .set_parent(d.parent())
            .set_page_token(token.clone())
            .send()
            .await
            .map_err(|e| api_error(e, "listing Cloud Run services"))?;
        for s in resp.services {
            let sa = s
                .template
                .as_ref()
                .map(|t| t.service_account.as_str())
                .unwrap_or("");
            if !removing.contains(&s.name) && sa.eq_ignore_ascii_case(email) {
                users.push(s.name.rsplit('/').next().unwrap_or(&s.name).to_string());
            }
        }
        if resp.next_page_token.is_empty() {
            return Ok(users);
        }
        token = resp.next_page_token;
    }
}

/// Builds the teardown plan from live state (read-only). Returns the items
/// and whether the service and the runtime account are to be deleted.
pub async fn plan(
    d: &Deployment,
    run: &Services,
    jobs: &Jobs,
    prov: &Provisioner<'_>,
    delete_images: bool,
    removing: &[String],
) -> Result<(Vec<Item>, bool, bool)> {
    let s = &d.service;
    let mut items = Vec::new();
    let name = d.service_name();

    // Job.
    let delete_job = if d.is_job() {
        let res = format!("Cloud Run job {}", d.service_id);
        match jobs.get_job().set_name(&name).send().await {
            Ok(job) => {
                crate::gcp::jobs::check_job_ownership(&job, &d.app, &d.stage)?;
                items.push(item(
                    Action::Delete,
                    res,
                    "created by runway (labels match); its executions go with it",
                ));
                true
            }
            Err(e) if is_not_found(&e) => {
                items.push(item(Action::Absent, res, "does not exist"));
                false
            }
            Err(e) => return Err(api_error(e, &format!("reading Cloud Run job {name}"))),
        }
    } else {
        false
    };

    // Service.
    let svc = match d.is_job() {
        true => Ok(None),
        false => run.get_service().set_name(&name).send().await.map(Some),
    };
    let svc = match svc {
        Ok(svc) => svc,
        Err(e) if is_not_found(&e) => None,
        Err(e) => return Err(api_error(e, &format!("reading Cloud Run service {name}"))),
    };
    let delete_service = delete_job
        || match &svc {
            None if d.is_job() => false,
            Some(svc) => {
                check_ownership(svc, &d.app, &d.stage, false)?;
                items.push(item(
                Action::Delete,
                format!("Cloud Run service {}", d.service_id),
                "created by runway (labels match); revisions, tag bindings and IAP/invoker policy go with it",
            ));
                true
            }
            None => {
                items.push(item(
                    Action::Absent,
                    format!("Cloud Run service {}", d.service_id),
                    "does not exist",
                ));
                false
            }
        };

    // Runtime service account and its grants.
    let email = &s.service_account;
    let mut delete_sa = false;
    let mut sa_absent = false;
    if s.identity.create {
        match prov.service_account_description(email).await? {
            None => {
                sa_absent = true;
                items.push(item(Action::Absent, format!("service account {email}"), "does not exist"));
            }
            Some(desc) if has_sa_marker(&desc, &d.app, Some(&d.stage), "runtime") => {
                let users = services_using(run, jobs, d, email, removing).await?;
                if users.is_empty() {
                    delete_sa = true;
                    items.push(item(
                        Action::Delete,
                        format!("service account {email}"),
                        "created by runway for this app and stage, not used by another service or job",
                    ));
                } else {
                    items.push(item(
                        Action::Keep,
                        format!("service account {email}"),
                        format!("still used by {}", users.join(", ")),
                    ));
                }
            }
            Some(_) => items.push(item(
                Action::Keep,
                format!("service account {email}"),
                "not created by runway for this app and stage (no ownership marker): it existed before",
            )),
        }
    } else {
        items.push(item(
            Action::Keep,
            format!("service account {email}"),
            format!("provided (`{}.identity.create` is false)", d.yaml_path()),
        ));
    }
    for r in &s.identity.roles {
        let res = format!("grant {} on {} to {}", r.role, r.target, email);
        if delete_sa {
            items.push(item(Action::Revoke, res, "the service account is deleted"));
        } else if sa_absent {
            items.push(item(
                Action::Absent,
                res,
                "the service account does not exist",
            ));
        } else {
            items.push(item(
                Action::Keep,
                res,
                "the service account is kept; runway cannot tell whether the grant predates it",
            ));
        }
    }

    // Data, APIs, shared infrastructure: always kept.
    for b in d.buckets.values() {
        items.push(item(
            Action::Keep,
            format!("bucket gs://{}", b.name),
            "holds data; undeploy never deletes buckets",
        ));
    }
    for sec in d.secrets.values() {
        items.push(item(
            Action::Keep,
            format!("secret {}", sec.name),
            "holds a value people added; undeploy never deletes secrets",
        ));
    }
    for (name, v) in &s.volumes {
        items.push(item(
            Action::Keep,
            format!("bucket gs://{} (volume {name})", v.bucket),
            "holds data",
        ));
    }
    if let Artifact::Build(b) = &d.artifact {
        items.push(item(
            Action::Keep,
            format!(
                "Artifact Registry repository {}/{}/{}",
                b.artifact_location, b.artifact_project, b.artifact_repository
            ),
            "shared build infrastructure",
        ));
        items.push(item(
            Action::Keep,
            format!("bucket gs://{}", b.source_bucket),
            "build sources (shared; archives expire through the lifecycle rule when runway created it)",
        ));
        items.push(item(
            Action::Keep,
            format!("service account {}", b.build_service_account),
            "shared build identity (used by every stage)",
        ));
    }
    if let Artifact::Promote(pr) = &d.artifact {
        items.push(item(
            Action::Keep,
            format!(
                "Artifact Registry repository {}/{}/{}",
                pr.artifact_location, pr.artifact_project, pr.artifact_repository
            ),
            "shared repository of promoted images",
        ));
    }
    if let Some(t) = crate::commands::release::stage_target(d) {
        let images = format!("images {}", t.image());
        items.push(if delete_images {
            item(Action::Delete, images, "--delete-images")
        } else {
            item(
                Action::Keep,
                images,
                "kept for a fast redeploy (use --delete-images to remove them)",
            )
        });
    }
    for (k, v) in &s.tags {
        items.push(item(
            Action::Keep,
            format!("tag value {k}/{v}"),
            "organization resource; only its binding to the service goes away",
        ));
    }
    if s.iap.enabled {
        items.push(item(
            Action::Keep,
            "IAP service agent",
            "Google-managed project identity",
        ));
    }
    items.push(item(
        Action::Keep,
        format!("APIs on {}", d.project),
        "never disabled by undeploy",
    ));
    Ok((items, delete_service, delete_sa))
}

fn print_items(items: &[Item]) {
    let p = crate::style::out();
    for i in items {
        let mark = match i.action {
            Action::Delete => p.red("- delete"),
            Action::Revoke => p.red("- revoke"),
            Action::Keep => p.green("= keep  "),
            Action::Absent => p.dim("  absent"),
        };
        let outcome = i
            .outcome
            .as_deref()
            .map(|o| format!(" [{o}]"))
            .unwrap_or_default();
        println!(
            "  {mark} {} {}{outcome}",
            i.resource,
            p.dim(&format!("({})", i.reason))
        );
    }
}

pub async fn run(ctx: &Context, args: UndeployArgs) -> Result<()> {
    if args.orphans && !args.stage.only.is_empty() {
        return Err(Error::config(
            "--orphans cannot be combined with --only (orphans are workloads no longer listed in runway.yaml)",
        ));
    }
    if args.preview.is_some() && (args.delete_images || args.release_urls) {
        return Err(Error::config(
            "--preview only removes a preview URL; it cannot be combined with --delete-images or --release-urls",
        ));
    }
    let cfg = crate::config::load(&ctx.config)?;
    let resolved = load(ctx, &args.stage.stage, &Overrides::default())?;
    let first = resolved.first();
    let p: &Progress = &ctx.progress;
    let mut retry = first.retry;
    if let Some(n) = args.retries {
        retry.attempts = n.saturating_add(1);
    }
    let selected = resolved.select(&args.stage.only)?;
    // Guard against deleting an Artifact Registry package shared with another stage.
    if args.delete_images && args.preview.is_none() {
        let my_packages: Vec<String> = selected
            .iter()
            .filter_map(|d| crate::commands::release::stage_target(d).map(|t| t.image()))
            .collect();
        let mut shared_with: Vec<(String, String)> = Vec::new();
        for other_stage in cfg.stage_names() {
            if other_stage == args.stage.stage {
                continue;
            }
            if let Ok(other_res) = crate::config::resolve(&cfg, &other_stage, &Overrides::default())
            {
                for od in &other_res.deployments {
                    if let Some(t) = crate::commands::release::stage_target(od)
                        && my_packages.contains(&t.image())
                    {
                        shared_with.push((t.image(), other_stage.clone()));
                    }
                }
            }
        }
        shared_with.sort();
        shared_with.dedup();
        if !shared_with.is_empty() {
            let details: Vec<String> = shared_with
                .iter()
                .map(|(img, st)| format!("{img} (also used by stage `{st}`)"))
                .collect();
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "refusing --delete-images: image package is shared across stages: {}",
                    details.join(", ")
                ),
            )
            .permanent()
            .hint("set a per-stage `provider.artifact_package` if you want stages to use separate Artifact Registry packages"));
        }
    }
    let session = connect(ctx, first).await?;
    let run_client = build_client!(Services, session)?;
    let jobs_client = build_client!(Jobs, session)?;
    // A teardown excludes every other run on the stage; removing one
    // preview shares it with other previews. The plan (no `--yes`) takes
    // nothing.
    let lease = match args.yes {
        false => crate::lease::Guard::none(),
        true => {
            crate::commands::take_lease(
                &resolved,
                &run_client,
                Some(&jobs_client),
                match args.preview {
                    Some(_) => crate::lease::Mode::Shared,
                    None => crate::lease::Mode::Exclusive,
                },
                &format!("runway undeploy --stage {} --yes", args.stage.stage),
                &args.lock,
                p,
            )
            .await?
        }
    };
    let outcome = async {
    if let Some(name) = &args.preview {
        return remove_previews(
            ctx,
            &resolved,
            &selected,
            &run_client,
            &jobs_client,
            name,
            &args,
            &lease.held(),
        )
        .await;
    }
    let prov = Provisioner::for_teardown(first, &session, &run_client)
        .await?
        .with_stack(&resolved);

    // The workloads to remove: those selected, or those runway.yaml dropped.
    let orphans;
    let targets: Vec<&Deployment> = if args.orphans {
        orphans = orphan_workloads(&resolved, &run_client, &jobs_client).await?;
        orphans.iter().collect()
    } else {
        selected.clone()
    };
    let removing: Vec<String> = targets.iter().map(|d| d.service_name()).collect();
    let mut items: Vec<Item> = Vec::new();
    let mut plans = Vec::new();
    for d in &targets {
        let (its, delete_service, delete_sa) =
            with_retry(&retry, p, "inspect current state", |_| {
                plan(
                    d,
                    &run_client,
                    &jobs_client,
                    &prov,
                    args.delete_images,
                    &removing,
                )
            })
            .await?;
        for i in its {
            if !items.iter().any(|x| x.resource == i.resource) {
                items.push(i);
            }
        }
        plans.push((*d, delete_service, delete_sa));
    }
    settle_accounts(&mut plans, &mut items);
    // Schedules: all of them with the whole stage, else those calling what is
    // removed. The scheduler account goes with the whole stage.
    let whole = args.stage.only.is_empty() && !args.orphans;
    // A stage without schedules makes no Cloud Scheduler call (as before
    // schedules existed), unless --orphans looks for those left behind.
    let (schedules, delete_invoker) = match resolved.scheduler.is_some() || args.orphans || whole {
        false => (Vec::new(), None),
        true => {
            plan_schedules(
                &resolved,
                &prov,
                &targets,
                whole || args.orphans,
                args.orphans,
                &mut items,
            )
            .await?
        }
    };
    // Workflows: all of them with the whole stage, those runway.yaml no
    // longer lists with --orphans. Likewise, no call without any.
    let (workflows, mut workflow_accounts) =
        match !resolved.workflows.is_empty() || args.orphans || whole {
            false => (Vec::new(), Vec::new()),
            true => plan_workflows(&resolved, &prov, &targets, whole, args.orphans, &mut items)
                .await?,
        };
    // An account a remaining workflow runs as (in any region, runway's or
    // not) is kept, as one a remaining service or job runs as.
    if plans.iter().any(|(_, _, delete_sa)| *delete_sa) || !workflow_accounts.is_empty() {
        let live = remaining_workflows(&prov, &workflows).await?;
        // The workflows' account may also be a service's or job's.
        let mut workload_users: Vec<(String, Vec<String>)> = Vec::new();
        for (email, _) in &workflow_accounts {
            let u = services_using(&run_client, &jobs_client, first, email, &removing).await?;
            workload_users.push((email.clone(), u));
        }
        let users = |email: &str| -> Vec<String> {
            let mut out: Vec<String> = workload_users
                .iter()
                .filter(|(e, _)| e == email)
                .flat_map(|(_, u)| u.clone())
                .collect();
            out.extend(workflow_users(live.as_deref(), email));
            out
        };
        keep_accounts_used_by_workflows(&mut plans, &mut workflow_accounts, &mut items, &users);
    }
    // Custom domains go with the whole stage, first: the load balancer
    // routes to the services.
    let domains_previous = match whole {
        false => None,
        true => domains_record(&resolved, &run_client, &jobs_client).await?,
    };
    if let Some(previous) = &domains_previous {
        let report = with_retry(&retry, p, "inspect custom domains", |_| {
            prov.teardown_domains(previous, false, args.release_urls)
        })
        .await?;
        domain_items(&report, &mut items);
    } else if !whole
        && targets
            .iter()
            .any(|d| !d.service.domains.is_empty() || d.service.preview_domain.is_some())
    {
        items.push(item(
            Action::Keep,
            "custom domains",
            "routed to what is removed until runway.yaml no longer lists them and the stage is deployed",
        ));
    }
    let label = if targets.is_empty() {
        format!("stage {}", args.stage.stage)
    } else {
        targets
            .iter()
            .map(|d| d.service_id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };

    if !args.yes {
        match ctx.output {
            OutputFormat::Json => print_json(&Report {
                service: label.clone(),
                executed: false,
                items,
            }),
            OutputFormat::Text => {
                println!(
                    "Undeploy plan for {} (stage {}) in {}/{}:",
                    if label.is_empty() { "nothing" } else { &label },
                    first.stage,
                    first.project,
                    first.region
                );
                print_items(&items);
                println!();
                let would_change = items
                    .iter()
                    .any(|i| matches!(i.action, Action::Delete | Action::Revoke));
                if would_change {
                    println!("Nothing was deleted. Re-run with --yes to apply.");
                } else {
                    println!("Nothing to delete.");
                }
            }
        }
        return Ok(());
    }

    prov.hold(lease.held());
    if let Some(previous) = &domains_previous {
        p.step("Removing custom domains");
        let report = with_retry(&retry, p, "remove custom domains", |_| async {
            prov.check_lease()?;
            prov.teardown_domains(previous, true, args.release_urls)
                .await
        })
        .await?;
        for n in prov.take_notes() {
            p.warn(n);
        }
        for c in &report.changes {
            mark(&mut items, c.trim_start_matches("- "), StepOutcome::Changed);
        }
    }
    // Triggers first, so nothing calls a target being deleted.
    let scheduler = prov.scheduler_client()?;
    for name in &schedules {
        let id = name.rsplit('/').next().unwrap_or(name).to_string();
        p.step(format!("Deleting schedule {id}"));
        let o = with_retry(&retry, p, "delete schedule", |_| async {
            prov.check_lease()?;
            let (app, stage) = (&first.app, &first.stage);
            Ok(
                match crate::gcp::scheduler::delete_owned(&scheduler, name, app, stage).await? {
                    true => StepOutcome::Changed,
                    false => StepOutcome::Unchanged,
                },
            )
        })
        .await?;
        mark(&mut items, &format!("schedule {id}"), o);
    }
    // Then the workflows they start, and the workflows' accounts.
    let client = match workflows.is_empty() && workflow_accounts.is_empty() {
        true => None,
        false => Some(prov.workflows_client()?),
    };
    for name in &workflows {
        let id = crate::gcp::workflows::short(name).to_string();
        p.step(format!("Deleting workflow {id}"));
        let client = client.as_ref().expect("built when there are workflows");
        let o = with_retry(&retry, p, "delete workflow", |_| async {
            prov.check_lease()?;
            Ok(
                match crate::gcp::workflows::delete_owned(client, name, &first.app, &first.stage)
                    .await?
                {
                    true => StepOutcome::Changed,
                    false => StepOutcome::Unchanged,
                },
            )
        })
        .await?;
        mark(&mut items, &format!("workflow {id}"), o);
    }
    for (email, roles) in &workflow_accounts {
        for r in roles {
            let res = format!("grant {} on {} to {}", r.role, r.target, email);
            let o = with_retry(&retry, p, &res, |_| prov.revoke_grant(email, r)).await?;
            mark(&mut items, &res, o);
        }
        p.step(format!("Deleting service account {email}"));
        let o = with_retry(&retry, p, "delete service account", |_| async {
            prov.check_lease()?;
            prov.delete_service_account(email).await
        })
        .await?;
        mark(&mut items, &format!("service account {email}"), o);
    }
    // The scheduler's account (nothing calls the targets any more), before
    // the workloads: the one holding the lease goes last. Its role on the
    // project (to start workflows) goes first.
    if let Some(email) = delete_invoker {
        if let Some(b) = scheduler_project_role(&resolved) {
            let res = format!("grant {} on {} to {}", b.role, b.target, email);
            let o = with_retry(&retry, p, &res, |_| prov.revoke_grant(&email, &b)).await?;
            mark(&mut items, &res, o);
        }
        p.step(format!("Deleting service account {email}"));
        let o = with_retry(&retry, p, "delete service account", |_| async {
            prov.check_lease()?;
            prov.delete_service_account(&email).await
        })
        .await?;
        mark(&mut items, &format!("service account {email}"), o);
    }
    let holder = resolved.holder().service_name();
    execute_all(
        &plans,
        &run_client,
        &jobs_client,
        &prov,
        &retry,
        p,
        &mut items,
        args.delete_images,
        args.timeout,
        Some(&holder),
    )
    .await?;

    match ctx.output {
        OutputFormat::Json => print_json(&Report {
            service: label.clone(),
            executed: true,
            items,
        }),
        OutputFormat::Text => {
            p.success(format!("{label} undeployed"));
            println!("Removed and kept resources:");
            print_items(&items);
        }
    }
    Ok(())
    }
    .await;
    lease.release(p).await;
    outcome
}

/// What runway set up for the stage's custom domains: the holder's record,
/// with what runway.yaml names (a lost record leaves nothing behind); `None`
/// when there is neither (no domain call is made).
async fn domains_record(
    r: &Resolved,
    run: &Services,
    jobs: &Jobs,
) -> Result<Option<crate::domains::Recorded>> {
    let recorded = crate::commands::plan::holder_records(r, run, jobs)
        .await?
        .domains;
    if recorded.is_none() && !crate::domains::configured(r) {
        return Ok(None);
    }
    let named = crate::domains::Recorded::of(&crate::domains::desired(r));
    Ok(Some(recorded.unwrap_or_default().union(&named)))
}

/// Undeploy items of a custom domains teardown.
fn domain_items(report: &crate::domains::Report, items: &mut Vec<Item>) {
    for c in &report.changes {
        items.push(item(
            Action::Delete,
            c.trim_start_matches("- "),
            "custom domains of the stage",
        ));
    }
    for (resource, reason) in &report.kept {
        items.push(item(Action::Keep, resource, reason));
    }
    for n in &report.notes {
        items.push(item(Action::Keep, "note", n));
    }
}

/// `--preview NAME`: the preview's URL on every selected service, and the
/// preview copy of every selected job.
#[allow(clippy::too_many_arguments)]
async fn remove_previews(
    ctx: &Context,
    resolved: &crate::config::Resolved,
    selected: &[&Deployment],
    run_client: &Services,
    jobs: &Jobs,
    name: &str,
    args: &UndeployArgs,
    held: &crate::lease::Held,
) -> Result<()> {
    let rec = crate::deploy::Reconciler {
        run: run_client,
        revisions: None,
        progress: &ctx.progress,
        poll: crate::poll::PollConfig::default(),
        timeout: args.timeout,
    };
    let services: Vec<&&Deployment> = selected.iter().filter(|d| !d.is_job()).collect();
    let single = services.len() == 1 && selected.len() == 1;
    let basis = crate::commands::preview_basis(resolved);
    let mut reports = Vec::new();
    for d in services {
        held.check()?;
        reports.push(
            crate::commands::traffic::remove_preview(
                ctx, d, &rec, name, &basis, held, args.yes, single,
            )
            .await?,
        );
    }
    let tag = crate::traffic::preview_tag(name, &basis)
        .map_err(|e| Error::config(format!("--preview: {e}")))?;
    for d in selected.iter().filter(|d| d.is_job()) {
        let id = format!("{}-{tag}", d.service_id);
        let full = format!("{}/jobs/{id}", d.parent());
        let found = match jobs.get_job().set_name(&full).send().await {
            Ok(j) => {
                crate::gcp::jobs::check_job_ownership(&j, &d.app, &d.stage)?;
                j.labels.get(crate::naming::LABEL_PREVIEW) == Some(&tag)
            }
            Err(e) if is_not_found(&e) => false,
            Err(e) => return Err(api_error(e, &format!("reading job {id}"))),
        };
        let action = match (found, args.yes) {
            (false, _) => "not_found",
            (true, false) => "would_remove",
            (true, true) => {
                held.check()?;
                ctx.progress.step(format!("Deleting preview job {id}"));
                let op = jobs.delete_job().set_name(&full).poller().until_done();
                match crate::poll::with_timeout_ctrl_c(
                    args.timeout,
                    op,
                    &format!("deleting job {id}"),
                )
                .await?
                {
                    Ok(_) => {}
                    Err(e) if is_not_found(&e) => {}
                    Err(e) => return Err(api_error(e, &format!("deleting job {id}"))),
                }
                "removed"
            }
        };
        if ctx.output == OutputFormat::Text {
            println!("preview job {id}: {}", action.replace('_', " "));
        }
        reports.push(crate::commands::traffic::PreviewRemoval {
            service: id,
            preview: name.to_string(),
            tag: found.then(|| tag.clone()),
            action,
        });
    }
    if ctx.output == OutputFormat::Json && !single {
        print_json(&reports);
    }
    Ok(())
}

/// Services and jobs runway deployed for this stage under a name
/// runway.yaml no longer lists, as deployments to tear down (their runtime
/// identity is the stage default: `identity` is left as provided).
pub(crate) async fn orphan_workloads(
    resolved: &crate::config::Resolved,
    run: &Services,
    jobs: &Jobs,
) -> Result<Vec<Deployment>> {
    let d = resolved.first();
    let known = |key: &str, job: bool| {
        resolved
            .deployments
            .iter()
            .any(|w| w.key.as_deref() == Some(key) && w.is_job() == job)
    };
    let ours = |labels: &std::collections::HashMap<String, String>| {
        crate::gcp::run::ownership_of(labels, &d.app, &d.stage) == crate::gcp::run::Ownership::Owned
            && !labels.contains_key(crate::naming::LABEL_PREVIEW)
    };
    let as_orphan = |key: &str, id: &str, job: bool| {
        let mut o = d.clone();
        o.key = Some(key.to_string());
        o.service_id = id.to_string();
        o.kind = match job {
            true => crate::config::WorkloadKind::Job(crate::config::JobSettings {
                tasks: 1,
                parallelism: 0,
                max_retries: 0,
            }),
            false => crate::config::WorkloadKind::Service,
        };
        o.service.identity.create = false;
        o.service.identity.roles.clear();
        o.service.volumes.clear();
        o.service.tags.clear();
        o.service.iap = Default::default();
        o
    };
    let mut out = Vec::new();
    let mut token = String::new();
    loop {
        let resp = run
            .list_services()
            .set_parent(d.parent())
            .set_page_token(token.clone())
            .send()
            .await
            .map_err(|e| api_error(e, "listing Cloud Run services"))?;
        for s in resp.services {
            if let Some(key) = s.labels.get(crate::naming::LABEL_NAME)
                && ours(&s.labels)
                && !known(key, false)
            {
                out.push(as_orphan(key, run_short(&s.name), false));
            }
        }
        if resp.next_page_token.is_empty() {
            break;
        }
        token = resp.next_page_token;
    }
    let mut token = String::new();
    loop {
        let resp = jobs
            .list_jobs()
            .set_parent(d.parent())
            .set_page_token(token.clone())
            .send()
            .await
            .map_err(|e| api_error(e, "listing Cloud Run jobs"))?;
        for j in resp.jobs {
            if let Some(key) = j.labels.get(crate::naming::LABEL_NAME)
                && ours(&j.labels)
                && !known(key, true)
            {
                out.push(as_orphan(key, run_short(&j.name), true));
            }
        }
        if resp.next_page_token.is_empty() {
            break;
        }
        token = resp.next_page_token;
    }
    Ok(out)
}

fn run_short(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Scheduler jobs to delete (full names) and the scheduler account, if it
/// goes too.
pub async fn plan_schedules(
    resolved: &crate::config::Resolved,
    prov: &Provisioner<'_>,
    targets: &[&Deployment],
    whole: bool,
    orphans_only: bool,
    items: &mut Vec<Item>,
) -> Result<(Vec<String>, Option<String>)> {
    let d = resolved.first();
    let mut names = Vec::new();
    if whole {
        let region = d.scheduler_region.clone();
        let parent = crate::gcp::scheduler::parent(&d.project, &region);
        let configured: Vec<String> = resolved
            .schedules
            .iter()
            .map(|s| crate::gcp::scheduler::job_name(&d.project, &region, &s.id))
            .collect();
        for j in
            crate::gcp::scheduler::list_owned(&prov.scheduler_client()?, &parent, &d.app, &d.stage)
                .await?
        {
            // --orphans: only those runway.yaml no longer lists.
            if !orphans_only || !configured.contains(&j.name) {
                names.push(j.name);
            }
        }
    } else {
        // Named in runway.yaml, but only deleted if runway created it.
        let client = prov.scheduler_client()?;
        for s in &resolved.schedules {
            if !targets
                .iter()
                .any(|t| t.service_id == s.target.resource_id())
            {
                continue;
            }
            let name = prov.schedule_name(s)?;
            match crate::gcp::scheduler::ownership(&client, &name, &d.app, &d.stage).await? {
                Some(true) => names.push(name),
                Some(false) => items.push(item(
                    Action::Keep,
                    format!("schedule {}", s.id),
                    "not created by runway for this app and stage (no description marker)",
                )),
                None => items.push(item(
                    Action::Absent,
                    format!("schedule {}", s.id),
                    "does not exist",
                )),
            }
        }
    }
    for n in &names {
        items.push(item(
            Action::Delete,
            format!("schedule {}", run_short(n)),
            "created by runway (description marker); it calls what is removed",
        ));
    }
    let mut invoker = None;
    if whole
        && !orphans_only
        && let Some(sc) = resolved.scheduler.as_ref().filter(|sc| sc.create)
    {
        let email = &sc.service_account;
        match prov.service_account_description(email).await? {
            Some(desc) if has_sa_marker(&desc, &d.app, Some(&d.stage), "scheduler") => {
                items.push(item(
                    Action::Delete,
                    format!("service account {email}"),
                    "the scheduler's account, created by runway for this app and stage",
                ));
                invoker = Some(email.clone());
            }
            Some(_) => items.push(item(
                Action::Keep,
                format!("service account {email}"),
                "not created by runway for this app and stage",
            )),
            None => {}
        }
    }
    Ok((names, invoker))
}

/// The live workflows that stay after this undeploy (`deleting`: full names
/// of those it deletes), in any region and whoever created them; `None`
/// when they cannot be listed. A workflow runway.yaml no longer names may
/// still run as an account, so `None` keeps every account (see
/// [`workflow_users`]), whatever runway.yaml lists.
pub async fn remaining_workflows(
    prov: &Provisioner<'_>,
    deleting: &[String],
) -> Result<Option<Vec<google_cloud_workflows_v1::model::Workflow>>> {
    match prov.live_workflows().await {
        Ok(l) => Ok(Some(
            l.into_iter()
                .filter(|w| !deleting.contains(&w.name))
                .collect(),
        )),
        Err(e) if e.kind == ErrorKind::Prerequisite => {
            tracing::debug!(error = %e.message, "workflows not listed");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The remaining workflows running as `email`, or why runway cannot tell.
pub fn workflow_users(
    remaining: Option<&[google_cloud_workflows_v1::model::Workflow]>,
    email: &str,
) -> Vec<String> {
    match remaining {
        None => vec!["workflows runway cannot list (workflows.workflows.list denied)".into()],
        Some(l) => l
            .iter()
            .filter(|w| crate::gcp::workflows::runs_as(w, email))
            .map(|w| format!("workflow {}", crate::gcp::workflows::short(&w.name)))
            .collect(),
    }
}

/// Keeps the accounts a remaining workflow runs as (`users` names them): a
/// workflow kept by `--only` may run as the runtime account of a service
/// being removed. Their plan entries say so, and their grants stay.
pub fn keep_accounts_used_by_workflows(
    plans: &mut [(&Deployment, bool, bool)],
    workflow_accounts: &mut Vec<(String, Vec<crate::config::RoleBinding>)>,
    items: &mut [Item],
    users: &dyn Fn(&str) -> Vec<String>,
) {
    let mut kept: Vec<(String, Vec<String>)> = Vec::new();
    let candidates = plans
        .iter()
        .filter(|(_, _, delete_sa)| *delete_sa)
        .map(|(d, _, _)| d.service.service_account.clone())
        .chain(workflow_accounts.iter().map(|(e, _)| e.clone()));
    for email in candidates {
        if kept.iter().any(|(e, _)| *e == email) {
            continue;
        }
        let u = users(&email);
        if !u.is_empty() {
            kept.push((email, u));
        }
    }
    for (email, users) in &kept {
        for (d, _, delete_sa) in plans.iter_mut() {
            if &d.service.service_account == email {
                *delete_sa = false;
            }
        }
        workflow_accounts.retain(|(e, _)| e != email);
        let account = format!("service account {email}");
        let grant_suffix = format!(" to {email}");
        for i in items.iter_mut() {
            if i.resource == account {
                i.action = Action::Keep;
                i.reason = format!("still used by {}", users.join(", "));
            } else if i.resource.starts_with("grant ")
                && i.resource.ends_with(&grant_suffix)
                && i.action == Action::Revoke
            {
                i.action = Action::Keep;
                i.reason =
                    "the service account is kept; runway cannot tell whether the grant predates it"
                        .into();
            }
        }
    }
}

/// The scheduler account's role on the project, when a schedule starts a
/// workflow.
fn scheduler_project_role(resolved: &Resolved) -> Option<crate::config::RoleBinding> {
    resolved
        .schedules
        .iter()
        .any(|s| matches!(s.target, crate::config::ScheduleTarget::Workflow { .. }))
        .then(|| crate::config::RoleBinding {
            role: crate::provision::WORKFLOWS_INVOKER_ROLE.into(),
            target: crate::config::RoleTarget::Project {
                project: resolved.first().project.clone(),
            },
        })
}

/// Workflows to delete (full names), and the workflow accounts to delete
/// with the project roles to revoke first: everything runway created for
/// the stage when `whole`, those runway.yaml no longer lists with
/// `orphans_only`. With `--only`, workflows calling what is removed stay.
pub async fn plan_workflows(
    resolved: &Resolved,
    prov: &Provisioner<'_>,
    targets: &[&Deployment],
    whole: bool,
    orphans_only: bool,
    items: &mut Vec<Item>,
) -> Result<(Vec<String>, Vec<(String, Vec<crate::config::RoleBinding>)>)> {
    let d = resolved.first();
    if !whole && !orphans_only {
        for w in &resolved.workflows {
            if targets.iter().any(|t| w.references(&t.service_id)) {
                items.push(item(
                    Action::Keep,
                    format!("workflow {}", w.id),
                    "it references what is removed; remove it from runway.yaml, then deploy the stage",
                ));
            }
        }
        return Ok((Vec::new(), Vec::new()));
    }
    let names: Vec<String> = match prov.orphan_workflows().await {
        // A stage that never had workflows (no permission to list them).
        Err(e) if resolved.workflows.is_empty() && e.kind == ErrorKind::Prerequisite => Vec::new(),
        Err(e) => return Err(e),
        Ok(left) => {
            let mut names: Vec<String> = left
                .into_iter()
                .filter_map(|s| match s {
                    crate::provision::Step::Unworkflow { name } => Some(name),
                    _ => None,
                })
                .collect();
            if !orphans_only {
                let client = prov.workflows_client()?;
                for w in &resolved.workflows {
                    let name = w.name(&d.project);
                    match crate::gcp::workflows::get(&client, &name).await? {
                        Some(live) if crate::gcp::workflows::owned(&live, &d.app, &d.stage) => {
                            names.push(name)
                        }
                        Some(_) => items.push(item(
                            Action::Keep,
                            format!("workflow {}", w.id),
                            "not created by runway for this app and stage (labels differ)",
                        )),
                        None => items.push(item(
                            Action::Absent,
                            format!("workflow {}", w.id),
                            "does not exist",
                        )),
                    }
                }
            }
            names
        }
    };
    for n in &names {
        items.push(item(
            Action::Delete,
            format!("workflow {}", crate::gcp::workflows::short(n)),
            if orphans_only {
                "created by runway (labels match); runway.yaml no longer lists it"
            } else {
                "created by runway (labels match); its executions go with it"
            },
        ));
    }
    let mut accounts: Vec<(String, Vec<crate::config::RoleBinding>)> = Vec::new();
    if whole && !orphans_only {
        let workload_accounts: Vec<&str> = resolved
            .deployments
            .iter()
            .map(|w| w.service.service_account.as_str())
            .collect();
        for w in resolved.workflows.iter().filter(|w| w.identity.create) {
            let email = &w.service_account;
            if workload_accounts.contains(&email.as_str()) {
                continue;
            }
            // Every role a workflow running as it was given (on the project
            // and elsewhere; those on removed services and jobs go with them).
            let mut roles: Vec<crate::config::RoleBinding> = Vec::new();
            for other in resolved
                .workflows
                .iter()
                .filter(|o| &o.service_account == email)
            {
                for b in &other.identity.roles {
                    if !roles.contains(b) {
                        roles.push(b.clone());
                    }
                }
                let log = crate::config::RoleBinding {
                    role: crate::provision::LOG_WRITER_ROLE.into(),
                    target: crate::config::RoleTarget::Project {
                        project: d.project.clone(),
                    },
                };
                if other.call_log_level != crate::config::CallLogLevel::None
                    && !roles.contains(&log)
                {
                    roles.push(log);
                }
            }
            if accounts.iter().any(|(e, _)| e == email) {
                continue;
            }
            match prov.service_account_description(email).await? {
                Some(desc) if has_sa_marker(&desc, &d.app, Some(&d.stage), "workflows") => {
                    items.push(item(
                        Action::Delete,
                        format!("service account {email}"),
                        "the workflows' account, created by runway for this app and stage",
                    ));
                    for r in &roles {
                        items.push(item(
                            Action::Revoke,
                            format!("grant {} on {} to {email}", r.role, r.target),
                            "the service account is deleted",
                        ));
                    }
                    accounts.push((email.clone(), roles));
                }
                Some(_) => items.push(item(
                    Action::Keep,
                    format!("service account {email}"),
                    "not created by runway for this app and stage",
                )),
                None => {}
            }
        }
        let invokers: Vec<&String> = resolved
            .workflows
            .iter()
            .flat_map(|w| &w.invokers)
            .collect();
        if !invokers.is_empty() {
            items.push(item(
                Action::Keep,
                format!(
                    "{} on project {} for {}",
                    crate::provision::WORKFLOWS_INVOKER_ROLE,
                    d.project,
                    invokers
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "a project-wide role other workflows of the project may rely on",
            ));
        }
    }
    Ok((names, accounts))
}

/// Whether an account is deleted is decided per account, not per workload:
/// when one removed workload's plan deletes it (runway created it for this
/// stage and nothing else runs as it), every removed workload using it
/// deletes it, whatever its own `identity.create`. Their plan entries then
/// say so: the account is deleted and every role it was given is revoked.
pub fn settle_accounts(plans: &mut [(&Deployment, bool, bool)], items: &mut [Item]) {
    let deleted: Vec<String> = plans
        .iter()
        .filter(|(_, _, delete_sa)| *delete_sa)
        .map(|(d, _, _)| d.service.service_account.clone())
        .collect();
    for (d, _, delete_sa) in plans.iter_mut() {
        if deleted.contains(&d.service.service_account) {
            *delete_sa = true;
        }
    }
    for email in &deleted {
        let account = format!("service account {email}");
        let grant_suffix = format!(" to {email}");
        for i in items.iter_mut() {
            if i.resource == account && i.action != Action::Delete {
                i.action = Action::Delete;
                i.reason =
                    "created by runway for this app and stage, not used by another service or job"
                        .into();
            } else if i.resource.starts_with("grant ") && i.resource.ends_with(&grant_suffix) {
                i.action = Action::Revoke;
                i.reason = "the service account is deleted".into();
            }
        }
    }
}

/// Tears down several workloads: every service and job first, then the
/// runtime accounts (each once), then images. An account shared by two
/// services is only deleted once neither runs any more, so a failure part
/// way never leaves a running service without its identity.
#[allow(clippy::too_many_arguments)]
pub async fn execute_all(
    plans: &[(&Deployment, bool, bool)],
    run: &Services,
    jobs: &Jobs,
    prov: &Provisioner<'_>,
    retry: &crate::retry::RetryConfig,
    p: &Progress,
    items: &mut [Item],
    delete_images: bool,
    timeout: std::time::Duration,
    last: Option<&str>,
) -> Result<()> {
    let phase = |delete_service, delete_sa, delete_images| Teardown {
        delete_service,
        delete_sa,
        delete_images,
        timeout,
    };
    // 1. Delete non-holder services/jobs first while the holder keeps the lease.
    let is_last = |d: &Deployment| last == Some(d.service_name().as_str());
    for (d, delete_service, _) in plans.iter().filter(|(d, _, _)| !is_last(d)) {
        prov.check_lease()?;
        execute(
            d,
            run,
            jobs,
            prov,
            retry,
            p,
            items,
            phase(*delete_service, false, false),
        )
        .await?;
    }
    // 2. Delete runtime service accounts while the lease is still held on the
    //    holder workload, revoking roles from every workload sharing each account.
    let mut done: Vec<&str> = Vec::new();
    for (d, _, delete_sa) in plans {
        let email = d.service.service_account.as_str();
        if *delete_sa && !done.contains(&email) {
            done.push(email);
            let merged = merge_sa_roles(d, email, plans);
            prov.check_lease()?;
            execute(
                &merged,
                run,
                jobs,
                prov,
                retry,
                p,
                items,
                phase(false, true, false),
            )
            .await?;
        }
    }
    // 3. Delete the workload holding the lease last so the lease stays in force
    //    until the end of the teardown.
    for (d, delete_service, _) in plans.iter().filter(|(d, _, _)| is_last(d)) {
        prov.check_lease()?;
        execute(
            d,
            run,
            jobs,
            prov,
            retry,
            p,
            items,
            phase(*delete_service, false, false),
        )
        .await?;
    }
    if delete_images {
        for (d, _, _) in plans {
            execute(
                d,
                run,
                jobs,
                prov,
                retry,
                p,
                items,
                phase(false, false, true),
            )
            .await?;
        }
    }
    Ok(())
}

/// Collects all explicit and implied (secrets, volumes) roles granted to `email`
/// across removed workloads so revoking before SA deletion leaves no dangling bindings.
fn merge_sa_roles(d: &Deployment, email: &str, plans: &[(&Deployment, bool, bool)]) -> Deployment {
    let mut merged = d.clone();
    for (other, _, _) in plans {
        if other.service.service_account != email {
            continue;
        }
        for role in &other.service.identity.roles {
            if !merged.service.identity.roles.contains(role) {
                merged.service.identity.roles.push(role.clone());
            }
        }
        for sec in other.service.all_secrets() {
            let b = crate::config::RoleBinding {
                role: "roles/secretmanager.secretAccessor".into(),
                target: crate::config::RoleTarget::Secret {
                    name: sec.full_name(&other.project),
                },
            };
            if !merged.service.identity.roles.contains(&b) {
                merged.service.identity.roles.push(b);
            }
        }
        for vol in other.service.volumes.values() {
            let role = if vol.read_only {
                "roles/storage.objectViewer"
            } else {
                "roles/storage.objectUser"
            };
            let b = crate::config::RoleBinding {
                role: role.into(),
                target: crate::config::RoleTarget::Bucket {
                    bucket: vol.bucket.clone(),
                },
            };
            if !merged.service.identity.roles.contains(&b) {
                merged.service.identity.roles.push(b);
            }
        }
    }
    merged
}

/// What a confirmed teardown deletes (from [`plan`]).
pub struct Teardown {
    pub delete_service: bool,
    pub delete_sa: bool,
    pub delete_images: bool,
    pub timeout: std::time::Duration,
}

/// Applies a teardown plan in reverse dependency order: service, grants,
/// runtime service account, images. Each step is idempotent and retried.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    d: &Deployment,
    run: &Services,
    jobs: &Jobs,
    prov: &Provisioner<'_>,
    retry: &crate::retry::RetryConfig,
    progress: &Progress,
    items: &mut [Item],
    what: Teardown,
) -> Result<()> {
    let retry = *retry;
    // 1. Service (and everything attached to it), or job.
    let name = d.service_name();
    let p = progress;
    if what.delete_service && d.is_job() {
        p.step(format!("Deleting Cloud Run job {}", d.service_id));
        let outcome = with_retry(&retry, p, "delete job", |_| async {
            let current = match jobs.get_job().set_name(&name).send().await {
                Ok(j) => j,
                Err(e) if is_not_found(&e) => return Ok(StepOutcome::Unchanged),
                Err(e) => return Err(api_error(e, &format!("reading {}", d.service_id))),
            };
            crate::gcp::jobs::check_job_ownership(&current, &d.app, &d.stage)
                .map_err(Error::permanent)?;
            let op = jobs
                .delete_job()
                .set_name(&name)
                .set_etag(&current.etag)
                .poller()
                .until_done();
            match tokio::time::timeout(what.timeout, op).await {
                Err(_) => Err(Error::new(ErrorKind::Timeout, "timed out deleting the job")),
                Ok(Ok(_)) => Ok(StepOutcome::Changed),
                Ok(Err(e)) if is_not_found(&e) => Ok(StepOutcome::Unchanged),
                Ok(Err(e)) => Err(api_error(e, &format!("deleting {}", d.service_id))
                    .hint("the deployer needs run.jobs.delete (roles/run.developer)")),
            }
        })
        .await?;
        mark(items, &format!("Cloud Run job {}", d.service_id), outcome);
    } else if what.delete_service {
        p.step(format!("Deleting Cloud Run service {}", d.service_id));
        let outcome = with_retry(&retry, p, "delete service", |_| async {
            // Every attempt re-reads the service: after an ambiguous failure
            // another process may have recreated it under the same name.
            let current = match run.get_service().set_name(&name).send().await {
                Ok(s) => s,
                Err(e) if is_not_found(&e) => return Ok(StepOutcome::Unchanged),
                Err(e) => return Err(api_error(e, &format!("reading {}", d.service_id))),
            };
            if crate::gcp::run::ownership(&current, &d.app, &d.stage)
                != crate::gcp::run::Ownership::Owned
            {
                return Err(Error::new(
                    ErrorKind::Conflict,
                    format!(
                        "{} is no longer owned by runway for app `{}` stage `{}`; not deleting it",
                        d.service_id, d.app, d.stage
                    ),
                )
                .permanent());
            }
            // The etag makes Cloud Run refuse if the service changed since this read.
            let op = run
                .delete_service()
                .set_name(&name)
                .set_etag(&current.etag)
                .poller()
                .until_done();
            match crate::poll::with_timeout_ctrl_c(
                what.timeout,
                op,
                &format!("deleting {}", d.service_id),
            )
            .await?
            {
                Ok(_) => Ok(StepOutcome::Changed),
                Err(e) if is_not_found(&e) => Ok(StepOutcome::Unchanged),
                Err(e) => Err(api_error(e, &format!("deleting {}", d.service_id))
                    .hint("the deployer needs run.services.delete (roles/run.developer)")),
            }
        })
        .await?;
        mark(
            items,
            &format!("Cloud Run service {}", d.service_id),
            outcome,
        );
    }

    // 2. Grants, then the runtime service account.
    if what.delete_sa {
        let email = &d.service.service_account;
        for r in &d.service.identity.roles {
            let res = format!("grant {} on {} to {}", r.role, r.target, email);
            p.info(format!("revoking {} on {}", r.role, r.target));
            let o = with_retry(&retry, p, &res, |_| prov.revoke_grant(email, r)).await?;
            mark(items, &res, o);
        }
        p.step(format!("Deleting service account {email}"));
        let o = with_retry(&retry, p, "delete service account", |_| {
            prov.delete_service_account(email)
        })
        .await?;
        mark(items, &format!("service account {email}"), o);
    }

    // 3. Images (opt-in): builds, or a promoting stage's copies.
    if what.delete_images
        && let Some(target) = crate::commands::release::stage_target(d)
    {
        p.step("Deleting images");
        let package = target.package();
        let o = with_retry(&retry, p, "delete images", |_| prov.delete_images(&package)).await?;
        mark(items, &format!("images {}", target.image()), o);
    }

    Ok(())
}

fn mark(items: &mut [Item], resource: &str, o: StepOutcome) {
    if let Some(i) = items.iter_mut().find(|i| i.resource == resource) {
        i.outcome = Some(
            match o {
                StepOutcome::Changed => "done",
                StepOutcome::Unchanged => "already gone",
            }
            .into(),
        );
    }
}
