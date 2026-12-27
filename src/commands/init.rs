//! `runway init`: scaffold a configuration and a small runnable example.
//! Existing files are never overwritten.

use crate::cli::{Context, InitArgs};
use crate::config::validate;
use crate::error::{Error, Result};
use crate::image_ref::ImageRef;
use crate::output::{OutputFormat, print_json};
use serde::Serialize;
use std::path::Path;

pub const EXAMPLE_MAIN_PY: &str = include_str!("../../examples/hello-python/main.py");

pub const EXAMPLE_DOCKERFILE: &str = include_str!("../../examples/hello-python/Dockerfile");

pub const EXAMPLE_DOCKERIGNORE: &str = include_str!("../../examples/hello-python/.dockerignore");

/// Commented options under `service:`, the same for both templates. Each
/// example is valid as is once uncommented (checked by a test).
const OPTIONAL_SERVICE: &str = r#"
  # Optional (uncomment what you need):
  # health_check: {path: /healthz}            # startup and liveness probes
  # ingress: internal                         # all (default), internal, internal-and-cloud-load-balancing
  # billing: instance-based                   # CPU always allocated (default: request-based)
  # startup_cpu_boost: true                   # more CPU while instances start
  # execution_environment: gen2               # gen1 or gen2 (default: Cloud Run chooses)
  # sandbox: true                             # run untrusted code with `sandbox do` (preview, gen2)
  # identity:                                 # create the runtime account and grant it roles
  #   create: true
  #   roles:
  #     - {role: roles/storage.objectViewer, bucket: my-bucket}
  # vpc: {network: default, subnet: default}  # Direct VPC egress (private ranges by default)
  # cloud_sql: [my-instance]                  # socket at /cloudsql/PROJECT:REGION:INSTANCE
  # iap: {enabled: true, members: [group:team@example.com]}   # sign-in with Google
  # custom_audiences: [https://api.example.com]               # extra ID token audiences

# More services, Cloud Run jobs and schedules (services:, jobs:, schedules:):
# https://runway.echaouchna.dev/docs/services-and-jobs/
"#;

fn source_config(app: &str, project: &str, region: &str) -> String {
    format!(
        r#"# runway.yaml - every option: https://runway.echaouchna.dev/docs/configuration/
version: 1
app: {app}

# Build resources below are yours, or created by runway with
# `create_build_resources: true`. runway never deletes them.
provider:
  project: {project}
  region: {region}
  artifact_repository: runway
  source_bucket: {project}-runway-sources
  build_service_account: runway-build@{project}.iam.gserviceaccount.com
  # create_build_resources: true   # create the repository, bucket and build account
  # enable_apis: true              # enable missing APIs on the project

# The Cloud Run service runway manages: one per stage, named <app>-<stage>.
service:
  source: .
  dockerfile: Dockerfile
  port: 8080
  cpu: "1"
  memory: 512Mi
  timeout_seconds: 60
  concurrency: 80
  min_instances: 0
  max_instances: 10
  public: false
  service_account: runway-runtime@{project}.iam.gserviceaccount.com
  env:
    LOG_LEVEL: info
  # Secret Manager references (values are never read by runway):
  # secrets:
  #   DATABASE_URL:
  #     secret: database-url
  #     version: "1"
{OPTIONAL_SERVICE}
# Stage overrides take precedence over the blocks above.
stages:
  dev:
    service:
      max_instances: 2
  prod:
    service:
      min_instances: 1
"#
    )
}

fn image_config(app: &str, project: &str, region: &str, image: &str) -> String {
    format!(
        r#"# runway.yaml - every option: https://runway.echaouchna.dev/docs/configuration/
version: 1
app: {app}

provider:
  project: {project}
  region: {region}

service:
  image: {image}
  port: 8080
  memory: 512Mi
  max_instances: 10
  public: false
  service_account: runway-runtime@{project}.iam.gserviceaccount.com
  env:
    LOG_LEVEL: info
{OPTIONAL_SERVICE}
stages:
  dev:
    service:
      max_instances: 2
  prod:
    service:
      min_instances: 1
"#
    )
}

/// Turns a directory name into a valid app name.
pub fn sanitize_app_name(raw: &str) -> String {
    let mut s: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s
        .trim_start_matches(|c: char| c == '-' || c.is_ascii_digit())
        .trim_end_matches('-')
        .to_string();
    let mut s: String = s.chars().take(30).collect();
    while s.ends_with('-') {
        s.pop();
    }
    if validate::name_component("app", &s, 40).is_ok() {
        s
    } else {
        "my-app".into()
    }
}

#[derive(Serialize)]
struct InitReport {
    created: Vec<String>,
    skipped: Vec<String>,
    app: String,
    project: String,
}

pub fn run(ctx: &Context, args: InitArgs) -> Result<()> {
    std::fs::create_dir_all(&args.dir)?;
    let dir_name = std::fs::canonicalize(&args.dir)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "my-app".into());
    let app = match args.app {
        Some(a) => {
            validate::name_component("app", &a, 40).map_err(Error::config)?;
            a
        }
        None => sanitize_app_name(&dir_name),
    };
    let project = args
        .project
        .or_else(|| {
            std::env::var("GOOGLE_CLOUD_PROJECT")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("CLOUDSDK_CORE_PROJECT")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "my-gcp-project".into());
    validate::project_id(&project).map_err(|e| Error::config(format!("--project: {e}")))?;
    validate::region(&args.region).map_err(|e| Error::config(format!("--region: {e}")))?;

    // `runway --config deploy/api.yaml init` writes `deploy/api.yaml` (creating
    // its parent directory if needed) when `--dir` is the default `.`.
    let config_target = match (&ctx.config_explicit, args.dir == Path::new(".")) {
        (Some(explicit), true) => {
            if let Some(parent) = explicit.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            explicit.clone()
        }
        _ => args
            .dir
            .join(ctx.config_name.as_deref().unwrap_or("runway.yaml")),
    };
    let config_name = ctx.config_name.as_deref().unwrap_or("runway.yaml");
    let mut files: Vec<(std::path::PathBuf, String)> = Vec::new();
    let has_dockerfile = args.dir.join("Dockerfile").exists();
    match &args.image {
        Some(image) => {
            ImageRef::parse(image).map_err(|e| Error::config(format!("--image: {e}")))?;
            files.push((
                config_target.clone(),
                image_config(&app, &project, &args.region, image),
            ));
        }
        None => {
            files.push((
                config_target.clone(),
                source_config(&app, &project, &args.region),
            ));
            if !has_dockerfile {
                files.push((args.dir.join("main.py"), EXAMPLE_MAIN_PY.to_string()));
                files.push((args.dir.join("Dockerfile"), EXAMPLE_DOCKERFILE.to_string()));
                files.push((
                    args.dir.join(".dockerignore"),
                    EXAMPLE_DOCKERIGNORE.to_string(),
                ));
            }
        }
    }

    let mut report = InitReport {
        created: vec![],
        skipped: vec![],
        app: app.clone(),
        project: project.clone(),
    };
    for (path, content) in files {
        if write_new(&path, &content)? {
            report.created.push(path.display().to_string());
        } else {
            report.skipped.push(path.display().to_string());
        }
    }

    match ctx.output {
        OutputFormat::Json => print_json(&report),
        OutputFormat::Text => {
            for c in &report.created {
                println!("{}  {c}", crate::style::out().green("created"));
            }
            for s in &report.skipped {
                println!(
                    "{}  {s} (already exists)",
                    crate::style::out().yellow("skipped")
                );
            }
            if has_dockerfile && args.image.is_none() {
                println!("found an existing Dockerfile; no example application generated");
            }
            println!();
            println!("Next steps:");
            let config_disp = config_target.display().to_string();
            let wrote_config = report.created.iter().any(|c| c == &config_disp);
            let mut step = 1;
            if args.dir != Path::new(".") {
                println!("  {step}. cd {}", args.dir.display());
                step += 1;
            }
            if wrote_config && project == "my-gcp-project" {
                println!("  {step}. Set `provider.project` in {config_disp}");
            } else {
                println!("  {step}. Review {config_disp}");
            }
            step += 1;
            if args.image.is_some() {
                println!(
                    "  {step}. Create the prerequisites (or set `provider.enable_apis: true` and `service.identity.create: true`): https://runway.echaouchna.dev/docs/getting-started/#prerequisites"
                );
            } else {
                println!(
                    "  {step}. Create the prerequisites (or set `provider.enable_apis: true`, `provider.create_build_resources: true` and `service.identity.create: true`): https://runway.echaouchna.dev/docs/getting-started/#prerequisites"
                );
            }
            step += 1;
            let flag = match (&ctx.config_explicit, args.dir == Path::new(".")) {
                (Some(explicit), true) if explicit != Path::new("runway.yaml") => {
                    format!(" -c {}", explicit.display())
                }
                _ if config_name != "runway.yaml" => format!(" -c {config_name}"),
                _ => String::new(),
            };
            println!("  {step}. runway{flag} validate && runway{flag} doctor --stage dev");
            step += 1;
            println!("  {step}. runway{flag} deploy --stage dev");
        }
    }
    Ok(())
}

/// Writes `content` only if `path` does not exist. Returns whether it was written.
fn write_new(path: &Path, content: &str) -> Result<bool> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut f) => {
            f.write_all(content.as_bytes())?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_app_name("My_Cool App"), "my-cool-app");
        assert_eq!(sanitize_app_name("api-v2"), "api-v2");
        assert_eq!(sanitize_app_name("123"), "my-app");
        assert_eq!(sanitize_app_name("2048-game"), "game");
        assert_eq!(sanitize_app_name("runway"), "runway");
    }

    #[test]
    fn generated_configs_are_valid() {
        for (yaml, needs_dockerfile) in [
            (
                source_config("hello", "my-gcp-project", "europe-west1"),
                true,
            ),
            (
                image_config("hello", "my-gcp-project", "europe-west1", "nginx:1.27"),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if needs_dockerfile {
                std::fs::write(dir.path().join("Dockerfile"), EXAMPLE_DOCKERFILE).unwrap();
            }
            let path = dir.path().join("runway.yaml");
            std::fs::write(&path, yaml).unwrap();
            let cfg = crate::config::load(&path).unwrap();
            for stage in ["dev", "prod"] {
                crate::config::resolve(&cfg, stage, &Default::default())
                    .unwrap_or_else(|d| panic!("{:#?}", d.errors));
            }
        }
    }

    /// Option lines (`# key: ...`, `#   nested`, `# - item`) uncommented;
    /// explanations (`# Capitalized text`) stay comments.
    fn uncomment_options(yaml: &str) -> String {
        yaml.lines()
            .map(|l| {
                let indent = l.len() - l.trim_start().len();
                match l.trim_start().strip_prefix("# ") {
                    Some(rest)
                        if indent > 0
                            && rest.starts_with(|c: char| {
                                c.is_ascii_lowercase() || c == ' ' || c == '-'
                            }) =>
                    {
                        format!("{}{rest}", &l[..indent])
                    }
                    _ => l.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn commented_options_are_valid_once_uncommented() {
        for (yaml, needs_dockerfile) in [
            (
                source_config("hello", "my-gcp-project", "europe-west1"),
                true,
            ),
            (
                image_config("hello", "my-gcp-project", "europe-west1", "nginx:1.27"),
                false,
            ),
        ] {
            let full = uncomment_options(&yaml);
            assert!(full.contains("\n  cloud_sql: [my-instance]"), "{full}");
            let dir = tempfile::tempdir().unwrap();
            if needs_dockerfile {
                std::fs::write(dir.path().join("Dockerfile"), EXAMPLE_DOCKERFILE).unwrap();
            }
            let path = dir.path().join("runway.yaml");
            std::fs::write(&path, &full).unwrap();
            let cfg = crate::config::load(&path).unwrap_or_else(|e| panic!("{e}\n{full}"));
            for stage in ["dev", "prod"] {
                let r = crate::config::resolve(&cfg, stage, &Default::default())
                    .unwrap_or_else(|d| panic!("{:#?}\n{full}", d.errors));
                let s = r.deployments[0].clone().service;
                assert!(s.vpc.is_some() && s.iap.enabled && s.identity.create);
            }
        }
    }
}
