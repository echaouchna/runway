use super::*;
use std::fs;

const FULL: &str = r#"
version: 1
app: hello-api

provider:
  project: my-gcp-project
  region: europe-west1
  artifact_repository: applications
  source_bucket: my-gcp-build-sources
  build_service_account: builds@my-gcp-project.iam.gserviceaccount.com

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
  service_account: runtime@my-gcp-project.iam.gserviceaccount.com

  env:
    LOG_LEVEL: info

  secrets:
    DATABASE_URL:
      secret: database-url
      version: "1"

stages:
  dev:
    service:
      max_instances: 2
  prod:
    service:
      min_instances: 1
"#;

/// Writes `yaml` as runway.yaml (plus a Dockerfile) into a temp dir and loads it.
fn load_str(yaml: &str) -> (tempfile::TempDir, LoadedConfig) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    let path = dir.path().join("runway.yaml");
    fs::write(&path, yaml).unwrap();
    let cfg = load(&path).unwrap();
    (dir, cfg)
}

fn resolve_ok(cfg: &LoadedConfig, stage: &str) -> Resolved {
    match resolve(cfg, stage, &Overrides::default()) {
        Ok(r) => r,
        Err(d) => panic!("unexpected errors: {:#?}", d.errors),
    }
}

fn resolve_err(cfg: &LoadedConfig, stage: &str) -> Vec<Issue> {
    match resolve(cfg, stage, &Overrides::default()) {
        Ok(_) => panic!("expected validation errors"),
        Err(d) => d.errors,
    }
}

fn has_error(errors: &[Issue], path: &str, needle: &str) -> bool {
    errors
        .iter()
        .any(|e| e.path == path && e.message.contains(needle))
}

#[test]
fn full_example_resolves_with_stage_overrides() {
    let (_d, cfg) = load_str(FULL);
    let dev = resolve_ok(&cfg, "dev").deployments[0].clone();
    assert_eq!(dev.service_id, "hello-api-dev");
    assert_eq!(dev.service.max_instances, 2);
    assert_eq!(dev.service.min_instances, 0);
    assert_eq!(dev.service.timeout_seconds, 60);
    assert_eq!(dev.service.env["LOG_LEVEL"], "info");
    assert_eq!(
        dev.service.secrets["DATABASE_URL"],
        SecretRef {
            secret: "database-url".into(),
            version: "1".into(),
            ..Default::default()
        }
    );
    match &dev.artifact {
        Artifact::Build(b) => {
            assert_eq!(
                b.strategy,
                BuildStrategy::Dockerfile {
                    path: "Dockerfile".into()
                }
            );
            assert_eq!(b.artifact_location, "europe-west1");
            assert_eq!(
                b.excluded,
                ["runway.yaml"],
                "config file is kept out of the build context"
            );
        }
        other => panic!("expected build, got {other:?}"),
    }

    let prod = resolve_ok(&cfg, "prod");
    assert_eq!(prod.deployments[0].clone().service.min_instances, 1);
    assert_eq!(prod.deployments[0].clone().service.max_instances, 10);
    assert!(
        prod.warnings
            .iter()
            .any(|w| w.path == "stages.prod.service.min_instances")
    );
}

#[test]
fn defaults_apply_when_fields_are_omitted() {
    let (_d, cfg) = load_str(
        r#"
version: 1
app: tiny
provider: { project: my-gcp-project, region: us-central1 }
service:
  image: us-docker.pkg.dev/cloudrun/container/hello
  service_account: rt@my-gcp-project.iam.gserviceaccount.com
stages: { dev: }
"#,
    );
    let s = resolve_ok(&cfg, "dev").deployments[0].clone().service;
    assert_eq!(s.port, DEFAULT_PORT);
    assert_eq!(s.cpu, "1");
    assert_eq!(s.memory, "512Mi");
    assert_eq!(s.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
    assert_eq!(s.concurrency, DEFAULT_CONCURRENCY);
    assert_eq!(
        (s.min_instances, s.max_instances),
        (0, DEFAULT_MAX_INSTANCES)
    );
    assert!(!s.public, "services are private by default");
}

#[test]
fn env_and_secret_maps_merge_and_null_removes() {
    let (_d, cfg) = load_str(
        r#"
version: 1
app: app
provider: { project: my-gcp-project, region: us-central1 }
service:
  image: nginx:1.27
  service_account: rt@my-gcp-project.iam.gserviceaccount.com
  env: { A: one, B: two, DEBUG: false }
  secrets:
    S1: { secret: s1, version: 1 }
    S2: { secret: s2, version: "2" }
stages:
  prod:
    provider: { project: my-prod-project }
    service:
      cpu: 2
      env: { B: override, A: null, NEW: 3 }
      secrets: { S2: null }
"#,
    );
    let d = resolve_ok(&cfg, "prod").deployments[0].clone();
    assert_eq!(
        d.project, "my-prod-project",
        "stage provider overrides base provider"
    );
    assert_eq!(d.service.cpu, "2", "numeric cpu accepted");
    let env: Vec<_> = d
        .service
        .env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    assert_eq!(env, ["B=override", "DEBUG=false", "NEW=3"]);
    assert_eq!(d.service.secrets.len(), 1);
    assert_eq!(d.service.secrets["S1"].version, "1");
}

#[test]
fn unknown_fields_are_rejected_with_location() {
    let err = parse(
        r#"
version: 1
app: x
provider: { project: my-gcp-project, region: us-central1 }
service:
  max_instance: 3
"#,
    )
    .unwrap_err();
    assert!(err.contains("max_instance"), "{err}");
    assert!(err.contains("unknown field"), "{err}");

    let err = parse("version: 1\napp: x\nprovider: {}\nextra: true\n").unwrap_err();
    assert!(err.contains("extra"), "{err}");
}

#[test]
fn invalid_values_are_reported_together() {
    let (_d, cfg) = load_str(
        r#"
version: 2
app: Hello_API
provider: { project: P, region: europe-west1-b }
service:
  image: nginx
  port: 70000
  cpu: "3"
  memory: 64Mi
  timeout_seconds: 0
  concurrency: 5000
  min_instances: 5
  max_instances: 2
  service_account: not-an-email
  env: { PORT: "1", "BAD-NAME": x }
  secrets:
    TOKEN: { secret: "bad/name", version: v1 }
stages: { dev: {} }
"#,
    );
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(&e, "version", "unsupported schema version"));
    assert!(has_error(&e, "app", "lowercase"));
    assert!(has_error(&e, "provider.project", "not a valid project ID"));
    assert!(has_error(&e, "provider.region", "not a valid region"));
    assert!(has_error(&e, "service.port", "between 1 and 65535"));
    assert!(has_error(&e, "service.cpu", "not supported"));
    assert!(has_error(&e, "service.memory", "between 128Mi and 32Gi"));
    assert!(has_error(
        &e,
        "service.timeout_seconds",
        "between 1 and 3600"
    ));
    assert!(has_error(&e, "service.concurrency", "between 1 and 1000"));
    assert!(has_error(&e, "service.min_instances", "must not exceed"));
    assert!(has_error(
        &e,
        "service.service_account",
        "not a service account"
    ));
    assert!(has_error(
        &e,
        "service.env.PORT",
        "set `port` in the same block"
    ));
    assert!(has_error(
        &e,
        "service.env.BAD-NAME",
        "not a valid environment variable"
    ));
    assert!(has_error(
        &e,
        "service.secrets.TOKEN.secret",
        "not a valid secret"
    ));
    assert!(has_error(
        &e,
        "service.secrets.TOKEN.version",
        "not a valid secret version"
    ));
}

#[test]
fn image_and_source_conflict_in_same_block() {
    let (_d, cfg) = load_str(
        r#"
version: 1
app: app
provider: { project: my-gcp-project, region: us-central1 }
service:
  image: nginx
  source: .
  service_account: rt@my-gcp-project.iam.gserviceaccount.com
stages: { dev: {} }
"#,
    );
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.image", "cannot be combined"),
        "{e:#?}"
    );
}

#[test]
fn stage_image_replaces_base_build_and_cli_image_wins() {
    let (_d, cfg) = load_str(
        FULL.replace(
            "  prod:\n    service:\n      min_instances: 1",
            "  prod:\n    service:\n      image: europe-west1-docker.pkg.dev/p/apps/hello:1.0",
        )
        .as_str(),
    );
    let prod = resolve_ok(&cfg, "prod").deployments[0].clone();
    assert!(
        matches!(prod.artifact, Artifact::Image { ref reference, ref origin, .. }
            if reference.ends_with("hello:1.0") && origin == "`stages.prod.service.image`"),
        "messages name where the image is set: {:?}",
        prod.artifact
    );
    let dev = resolve_ok(&cfg, "dev").deployments[0].clone();
    assert!(matches!(dev.artifact, Artifact::Build(_)));

    let o = Overrides {
        image: Some("nginx@sha256:".to_string() + &"b".repeat(64)),
        target: None,
    };
    let dev = resolve(&cfg, "dev", &o).unwrap().deployments[0].clone();
    assert!(
        matches!(dev.artifact, Artifact::Image { ref parsed, ref origin, .. }
            if parsed.digest.is_some() && origin == "`--image`")
    );
}

#[test]
fn messages_name_each_workload_by_its_block() {
    let (_d, cfg) = load_multi(MULTI);
    let paths: Vec<String> = resolve_ok(&cfg, "prod")
        .deployments
        .iter()
        .map(|d| d.yaml_path())
        .collect();
    assert_eq!(paths, ["service", "services.web", "jobs.migrate"]);

    // `PORT` points at `port` in the block it is set in; jobs have no port.
    let yaml = MULTI
        .replace(
            "    env:\n      SHARED: null\n",
            "    env:\n      SHARED: null\n      PORT: \"8080\"\n",
        )
        .replace(
            "    max_retries: 1\n",
            "    max_retries: 1\n    env: {PORT: \"1\"}\n",
        );
    let (_d, cfg) = load_multi(&yaml);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "services.web.env.PORT", "set `port` in the same block"),
        "{e:#?}"
    );
    let job = e
        .iter()
        .find(|i| i.path == "jobs.migrate.env.PORT")
        .unwrap();
    assert!(
        job.message.contains("reserved") && !job.message.contains("port"),
        "{job:?}"
    );
}

#[test]
fn source_builds_require_build_infrastructure_and_dockerfile() {
    let (dir, cfg) = load_str(
        r#"
version: 1
app: app
provider: { project: my-gcp-project, region: us-central1 }
service:
  source: .
  dockerfile: docker/Dockerfile.prod
  service_account: rt@my-gcp-project.iam.gserviceaccount.com
stages: { dev: {} }
"#,
    );
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(
        &e,
        "provider.artifact_repository",
        "required for source builds"
    ));
    assert!(has_error(
        &e,
        "provider.source_bucket",
        "required for source builds"
    ));
    assert!(has_error(
        &e,
        "provider.build_service_account",
        "required for source builds"
    ));
    assert!(has_error(&e, "service.dockerfile", "not found"));
    drop(dir);
}

#[test]
fn dockerfile_must_stay_inside_context() {
    let (_d, cfg) = load_str(&FULL.replace("dockerfile: Dockerfile", "dockerfile: ../Dockerfile"));
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(
        &e,
        "service.dockerfile",
        "inside the build context"
    ));
}

#[test]
fn unknown_stage_lists_defined_stages() {
    let (_d, cfg) = load_str(FULL);
    let e = resolve_err(&cfg, "staging");
    assert!(
        has_error(&e, "stages", "defined stages: dev, prod"),
        "{e:#?}"
    );
}

#[test]
fn runtime_service_account_is_required() {
    let (_d, cfg) = load_str(&FULL.replace(
        "  service_account: runtime@my-gcp-project.iam.gserviceaccount.com\n",
        "",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(&e, "service.service_account", "required"));
}

#[test]
fn service_name_length_is_bounded() {
    let long_app = "a".repeat(40);
    let (_d, cfg) = load_str(
        &FULL
            .replace("app: hello-api", &format!("app: {long_app}"))
            .replace("  dev:\n", "  development-us:\n"),
    );
    let e = resolve_err(&cfg, "development-us");
    assert!(has_error(&e, "app", "exceeds 49 characters"), "{e:#?}");
}

#[test]
fn env_and_secret_name_collision() {
    let (_d, cfg) = load_str(&FULL.replace("LOG_LEVEL: info", "DATABASE_URL: plain"));
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(
        &e,
        "service.secrets.DATABASE_URL",
        "both in env and secrets"
    ));
}

#[test]
fn warnings_for_sensitive_env_and_latest_secret() {
    let (_d, cfg) = load_str(
        &FULL
            .replace("LOG_LEVEL: info", "API_TOKEN: abc")
            .replace("version: \"1\"", "version: latest"),
    );
    let r = resolve_ok(&cfg, "dev");
    assert!(r.warnings.iter().any(|w| w.path == "service.env.API_TOKEN"));
    assert!(
        r.warnings
            .iter()
            .any(|w| w.path == "service.secrets.DATABASE_URL.version")
    );
}

#[test]
fn missing_config_file_hints_init() {
    let err = load(Path::new("/definitely/not/here/runway.yaml")).unwrap_err();
    assert_eq!(err.kind, crate::error::ErrorKind::Config);
    assert!(err.hints.iter().any(|h| h.contains("runway init")));
}
#[test]
fn parse_errors_are_user_friendly() {
    let e = parse("version: 1\napp: x\nprovider: {}\nservice:\n  port: abc\n").unwrap_err();
    assert!(e.contains("expected an integer"), "{e}");
    let e = parse("version: 1\napp: x\napp: y\nprovider: {}\n").unwrap_err();
    assert!(e.contains("duplicate mapping key: app"), "{e}");
    assert!(!e.contains("DuplicateKeyPolicy"), "{e}");
}

const INFRA: &str = r#"
version: 1
app: gcptree
provider: { project: my-gcp-project, region: europe-west1 }
service:
  image: europe-west1-docker.pkg.dev/my-gcp-project/apps/gcptree:1
  service_account: gcptree-run@my-gcp-project.iam.gserviceaccount.com
  identity:
    create: true
    roles:
      - { role: roles/bigquery.dataViewer, dataset: "billing-data-1234:billingdata" }
      - { role: roles/secretmanager.secretAccessor, secret: api-key }
  tags: { "123456789012/env": dev, "123456789012/team": finops }
  volumes:
    cache: { bucket: my-cache, mount_path: /mnt/cache }
    assets: { bucket: my-assets, mount_path: /mnt/assets, read_only: true }
  iap: { members: [group:finops@example.com] }
retry: { attempts: 5, delay: 2s }
stages:
  dev: {}
  prod:
    service:
      tags: { "123456789012/env": prod, "123456789012/team": null }
      volumes: { assets: null }
      iap: { enabled: false }
      identity: { create: false }
"#;

#[test]
fn infrastructure_fields_resolve_with_stage_overrides() {
    let (_d, cfg) = load_str(INFRA);
    let dev = resolve_ok(&cfg, "dev").deployments[0].clone();
    let s = &dev.service;
    assert!(s.identity.create);
    assert_eq!(s.identity.roles.len(), 2);
    assert_eq!(
        s.identity.roles[0].target,
        RoleTarget::Dataset {
            project: "billing-data-1234".into(),
            dataset: "billingdata".into()
        }
    );
    assert_eq!(
        s.identity.roles[1].target,
        RoleTarget::Secret {
            name: "projects/my-gcp-project/secrets/api-key".into()
        },
        "secret IDs resolve in the provider project"
    );
    assert_eq!(s.tags.len(), 2);
    assert!(s.volumes["assets"].read_only);
    assert!(!s.volumes["cache"].read_only, "read_only defaults to false");
    assert!(
        s.iap.enabled,
        "iap.enabled defaults to true when the block is present"
    );
    assert_eq!(dev.retry.attempts, 5);
    assert_eq!(dev.retry.delay, std::time::Duration::from_secs(2));
    assert_eq!(
        dev.retry.max_delay,
        std::time::Duration::from_secs(60),
        "default kept"
    );

    let prod = resolve_ok(&cfg, "prod").deployments[0].clone();
    let s = &prod.service;
    assert_eq!(s.tags.len(), 1, "null removes an inherited tag");
    assert_eq!(s.tags["123456789012/env"], "prod");
    assert!(
        !s.volumes.contains_key("assets"),
        "null removes an inherited volume"
    );
    assert!(
        !s.iap.enabled && s.iap.members.is_empty(),
        "stage block replaces iap"
    );
    assert!(
        !s.identity.create && s.identity.roles.is_empty(),
        "stage block replaces identity"
    );
}

#[test]
fn retry_defaults_without_block() {
    let (_d, cfg) = load_str(FULL);
    let r = resolve_ok(&cfg, "dev").deployments[0].clone().retry;
    assert_eq!(r, crate::retry::RetryConfig::default());
}

#[test]
fn duplicate_mount_paths_and_default_sa_creation_are_rejected() {
    let (_d, cfg) = load_str(
        &INFRA
            .replace("mount_path: /mnt/assets", "mount_path: /mnt/cache")
            .replace(
                "gcptree-run@my-gcp-project.iam.gserviceaccount.com",
                "123-compute@developer.gserviceaccount.com",
            ),
    );
    let e = resolve_err(&cfg, "dev");
    assert!(
        e.iter().any(|i| i.message.contains("mounted twice")),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.identity.create", "user-managed"),
        "{e:#?}"
    );
}

const VARS: &str = r#"
version: 1
app: gcptree
vars: { job_project: billing-data-1234, group: "group:finops@example.com" }
provider:
  project: my-gcp-project
  region: europe-west1
  enable_apis: true
  apis: [telemetry.googleapis.com]
buckets:
  cache: { name: "${project}-${app}-cache", delete_after_days: 30, labels: { team: finops } }
service:
  image: nginx@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  service_account: "${app}-run@${project}.iam.gserviceaccount.com"
  identity:
    roles:
      - { role: roles/bigquery.jobUser, project: "${vars.job_project}" }
      - { role: roles/storage.objectUser, bucket: "${buckets.cache}" }
  env:
    GCPTREE_CACHE_BUCKET: "gs://${buckets.cache}/${stage}"
    PRICE: "$$5"
  iap: { members: ["${vars.group}"] }
stages:
  prod: {}
  dev:
    vars: { job_project: billing-dev }
"#;

#[test]
fn variables_interpolate_everywhere_and_stages_override_them() {
    let (_d, cfg) = load_str(VARS);
    let prod = resolve_ok(&cfg, "prod").deployments[0].clone();
    assert_eq!(
        prod.service.service_account,
        "gcptree-run@my-gcp-project.iam.gserviceaccount.com"
    );
    assert_eq!(prod.buckets["cache"].name, "my-gcp-project-gcptree-cache");
    assert_eq!(
        prod.buckets["cache"].location, "europe-west1",
        "bucket location defaults to the region"
    );
    assert_eq!(prod.buckets["cache"].delete_after_days, Some(30));
    assert_eq!(
        prod.service.env["GCPTREE_CACHE_BUCKET"],
        "gs://my-gcp-project-gcptree-cache/prod"
    );
    assert_eq!(prod.service.env["PRICE"], "$5", "$$ escapes a dollar");
    assert_eq!(prod.service.iap.members, ["group:finops@example.com"]);
    assert_eq!(
        prod.service.identity.roles[0].target,
        RoleTarget::Project {
            project: "billing-data-1234".into()
        }
    );
    assert_eq!(
        prod.service.identity.roles[1].target,
        RoleTarget::Bucket {
            bucket: "my-gcp-project-gcptree-cache".into()
        }
    );
    assert!(prod.apis.enable);
    assert_eq!(prod.apis.extra, ["telemetry.googleapis.com"]);

    let dev = resolve_ok(&cfg, "dev").deployments[0].clone();
    assert_eq!(
        dev.service.identity.roles[0].target,
        RoleTarget::Project {
            project: "billing-dev".into()
        },
        "stage vars override top-level vars"
    );
    assert_eq!(
        dev.service.env["GCPTREE_CACHE_BUCKET"],
        "gs://my-gcp-project-gcptree-cache/dev"
    );
}

#[test]
fn interpolation_and_bucket_errors_are_reported() {
    let (_d, cfg) = load_str(
        &VARS
            .replace("${vars.job_project}", "${vars.missing}")
            .replace(
                "delete_after_days: 30",
                "delete_after_days: 0, location: \"moon base\"",
            )
            .replace("telemetry.googleapis.com", "telemetry")
            .replace("team: finops", "Team: x"),
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "service.identity.roles[0].project",
            "unknown variable `${vars.missing}`"
        ),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "buckets.cache.delete_after_days", "between 1 and 36500"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "buckets.cache.location", "not a bucket location"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "provider.apis[0]", "not an API service name"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "buckets.cache.labels.Team", "label key"),
        "{e:#?}"
    );
}

#[test]
fn build_resources_require_a_user_managed_build_account() {
    let (_d, cfg) = load_str(&FULL.replace(
        "  build_service_account: builds@my-gcp-project.iam.gserviceaccount.com",
        "  build_service_account: 123-compute@developer.gserviceaccount.com\n  create_build_resources: true",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "provider.build_service_account", "user-managed"),
        "{e:#?}"
    );
}

#[test]
fn buildpacks_are_used_transparently_without_a_dockerfile() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("package.json"), "{}").unwrap();
    let path = dir.path().join("runway.yaml");
    let yaml = r#"
version: 1
app: gcptree
provider: { project: my-gcp-project, region: europe-west1, create_build_resources: true }
service:
  source: .
  service_account: "gcptree-run@${project}.iam.gserviceaccount.com"
stages: { prod: {}, custom: { service: { builder: "gcr.io/buildpacks/builder:google-22" } } }
"#;
    std::fs::write(&path, yaml).unwrap();
    let cfg = load(&path).unwrap();
    let d = resolve_ok(&cfg, "prod").deployments[0].clone();
    let Artifact::Build(b) = &d.artifact else {
        panic!("expected a build")
    };
    assert_eq!(
        b.strategy,
        BuildStrategy::Buildpacks {
            builder: DEFAULT_BUILDER.into()
        }
    );
    // Build resource names default when runway creates them.
    assert_eq!(b.artifact_repository, "runway");
    assert_eq!(b.source_bucket, "my-gcp-project-runway-sources");
    assert_eq!(
        b.build_service_account,
        "runway-build@my-gcp-project.iam.gserviceaccount.com"
    );

    let custom = resolve_ok(&cfg, "custom").deployments[0].clone();
    let Artifact::Build(b) = &custom.artifact else {
        panic!()
    };
    assert_eq!(
        b.strategy,
        BuildStrategy::Buildpacks {
            builder: "gcr.io/buildpacks/builder:google-22".into()
        }
    );

    // A Dockerfile in the context is picked up automatically.
    std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    let d = resolve_ok(&cfg, "prod").deployments[0].clone();
    let Artifact::Build(b) = &d.artifact else {
        panic!()
    };
    assert_eq!(
        b.strategy,
        BuildStrategy::Dockerfile {
            path: "Dockerfile".into()
        }
    );

    // Explicit dockerfile + builder is a conflict; names are required without create_build_resources.
    std::fs::write(
        &path,
        yaml.replace(
            "builder: \"gcr.io/buildpacks/builder:google-22\"",
            "builder: x, dockerfile: Dockerfile",
        )
        .replace(", create_build_resources: true", ""),
    )
    .unwrap();
    let cfg = load(&path).unwrap();
    let e = resolve_err(&cfg, "custom");
    assert!(
        e.iter().any(|i| i.message.contains("mutually exclusive")),
        "{e:#?}"
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "provider.source_bucket", "create_build_resources"),
        "{e:#?}"
    );
}

#[test]
fn ingress_is_configurable_and_validated() {
    let (_d, cfg) = load_str(&FULL.replace(
        "  public: false\n",
        "  public: false\n  ingress: internal-and-cloud-load-balancing\n",
    ));
    assert_eq!(
        resolve_ok(&cfg, "dev").deployments[0]
            .clone()
            .service
            .ingress,
        "internal-and-cloud-load-balancing"
    );
    let (_d, cfg) = load_str(FULL);
    assert_eq!(
        resolve_ok(&cfg, "dev").deployments[0]
            .clone()
            .service
            .ingress,
        "all",
        "default"
    );
    let (_d, cfg) = load_str(&FULL.replace(
        "  public: false\n",
        "  public: false\n  ingress: everywhere\n",
    ));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "service.ingress",
        "internal-and-cloud-load-balancing"
    ));
}

#[test]
fn health_check_defaults_overrides_and_limits() {
    let with = |hc: &str| FULL.replace("  public: false\n", &format!("  public: false\n{hc}"));
    let (_d, cfg) = load_str(&with("  health_check:\n    path: /healthz\n"));
    let hc = resolve_ok(&cfg, "dev").deployments[0]
        .clone()
        .service
        .health_check
        .unwrap();
    assert_eq!(hc.path, "/healthz");
    assert_eq!(hc.startup, ProbeSettings::STARTUP);
    assert_eq!(
        hc.liveness,
        Some(ProbeSettings::LIVENESS),
        "liveness on by default"
    );

    let (_d, cfg) = load_str(&with(
        "  health_check:\n    path: /healthz\n    startup: { period_seconds: 5, failure_threshold: 24 }\n    liveness: false\n",
    ));
    let hc = resolve_ok(&cfg, "dev").deployments[0]
        .clone()
        .service
        .health_check
        .unwrap();
    assert_eq!(
        (
            hc.startup.period_seconds,
            hc.startup.failure_threshold,
            hc.startup.timeout_seconds
        ),
        (5, 24, 3)
    );
    assert_eq!(hc.liveness, None);

    let (_d, cfg) = load_str(&with(
        "  health_check:\n    path: healthz\n    startup: { period_seconds: 300, timeout_seconds: 400 }\n    liveness: { period_seconds: 5, timeout_seconds: 10 }\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.health_check.path", "absolute HTTP path"),
        "{e:#?}"
    );
    assert!(
        has_error(
            &e,
            "service.health_check.startup.period_seconds",
            "between 1 and 240"
        ),
        "{e:#?}"
    );
    assert!(
        has_error(
            &e,
            "service.health_check.liveness.timeout_seconds",
            "must not exceed period_seconds"
        ),
        "{e:#?}"
    );

    let (_d, cfg) = load_str(FULL);
    assert!(
        resolve_ok(&cfg, "dev").deployments[0]
            .clone()
            .service
            .health_check
            .is_none(),
        "Cloud Run's default TCP probe"
    );
}

#[test]
fn project_tags_are_validated() {
    let (_d, cfg) = load_str(&FULL.replace(
        "  region: europe-west1\n",
        "  region: europe-west1\n  tags:\n    \"210987654321/allowIngressAllForCloudRun\": allow-ingress-all\n",
    ));
    let d = resolve_ok(&cfg, "dev").deployments[0].clone();
    assert_eq!(
        d.project_tags["210987654321/allowIngressAllForCloudRun"],
        "allow-ingress-all"
    );
    let (_d, cfg) = load_str(&FULL.replace(
        "  region: europe-west1\n",
        "  region: europe-west1\n  tags:\n    allowIngressAllForCloudRun: allow/ingress\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        e.iter()
            .filter(|i| i.path == "provider.tags.allowIngressAllForCloudRun")
            .count()
            == 2,
        "{e:#?}"
    );
}

#[test]
fn bootstrap_and_otel_collector_settings() {
    let with =
        |extra: &str| FULL.replace("  public: false\n", &format!("  public: false\n{extra}"));
    let (_d, cfg) = load_str(&with("  bootstrap: {}\n  otel_collector: {}\n"));
    let d = resolve_ok(&cfg, "dev").deployments[0].clone();
    let bs = d.service.bootstrap.unwrap();
    assert_eq!(
        (bs.image, bs.ingress.as_str()),
        (None, "internal"),
        "default: the real app with internal ingress"
    );
    let o = d.service.otel_collector.unwrap();
    assert!(
        !o.pinned,
        "no version: newest release looked up at plan/deploy time"
    );
    assert_eq!(
        o.image,
        format!("{OTEL_COLLECTOR_IMAGE}:{OTEL_COLLECTOR_VERSION}"),
        "offline fallback"
    );
    assert_eq!(o.config, OTEL_COLLECTOR_DEFAULT_CONFIG);
    assert_eq!(
        d.service.env["OTEL_EXPORTER_OTLP_ENDPOINT"],
        "http://localhost:4318"
    );
    for role in OTEL_COLLECTOR_ROLES {
        assert!(
            d.service.identity.roles.iter().any(|r| r.role == *role),
            "{role}"
        );
    }

    let (_d, cfg) = load_str(&with(
        "  otel_collector: { version: \"0.156.1\", cpu: \"2\", memory: 1Gi }\n",
    ));
    let o = resolve_ok(&cfg, "dev").deployments[0]
        .clone()
        .service
        .otel_collector
        .unwrap();
    assert!(o.pinned);
    assert!(o.image.ends_with(":0.156.1"));
    assert_eq!((o.cpu.as_str(), o.memory.as_str()), ("2", "1Gi"));

    let (_d, cfg) = load_str(&with("  otel_collector: { enabled: false }\n"));
    assert!(
        resolve_ok(&cfg, "dev").deployments[0]
            .clone()
            .service
            .otel_collector
            .is_none()
    );

    let (_d, cfg) = load_str(&with("  bootstrap: { ingress: everywhere }\n"));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "service.bootstrap.ingress",
        "internal"
    ));

    // An explicit endpoint elsewhere is kept, with a warning.
    let (_d, cfg) = load_str(&with("  otel_collector: {}\n").replace(
        "LOG_LEVEL: info",
        "LOG_LEVEL: info\n    OTEL_EXPORTER_OTLP_ENDPOINT: https://telemetry.googleapis.com",
    ));
    let r = resolve_ok(&cfg, "dev");
    assert_eq!(
        r.deployments[0].clone().service.env["OTEL_EXPORTER_OTLP_ENDPOINT"],
        "https://telemetry.googleapis.com"
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w.message.contains("bypasses the otel_collector"))
    );
}

#[test]
fn managed_secrets_and_secret_files() {
    let with = |top: &str, secrets: &str| {
        FULL.replacen("service:\n", &format!("{top}service:\n"), 1)
            .replace(
                "      secret: database-url\n      version: \"1\"\n",
                &format!("      secret: database-url\n      version: \"1\"\n{secrets}"),
            )
    };
    let (_d, cfg) = load_str(&with(
        "secrets:\n  token:\n    adders: [group:devops@example.com]\n  cert:\n    name: \"${app}-${stage}-cert\"\n    locations: []\n",
        "    TOKEN: { secret: \"${secrets.token}\" }\n    cert: { secret: \"${secrets.cert}\", path: /secrets/cert/tls.pem }\n",
    ));
    let r = resolve_ok(&cfg, "dev");
    let d = r.deployments[0].clone();
    assert_eq!(d.secrets["token"].name, "token", "name defaults to the key");
    assert_eq!(d.secrets["token"].locations, ["europe-west1"]);
    assert_eq!(d.secrets["cert"].name, "hello-api-dev-cert");
    assert!(
        d.secrets["cert"].locations.is_empty(),
        "[] = automatic replication"
    );
    assert!(
        r.warnings.iter().any(|w| w.path == "secrets.cert.adders"),
        "warns when nobody can add the value"
    );
    let token = &d.service.secrets["TOKEN"];
    assert_eq!((token.version.as_str(), token.pin_latest), ("latest", true));
    let cert = &d.service.secrets["cert"];
    assert_eq!((cert.version.as_str(), cert.pin_latest), ("latest", false));
    assert_eq!(d.service.secrets["DATABASE_URL"].version, "1");

    // A secret file needs its own directory.
    let (_d, cfg) = load_str(&with("", "    a: { secret: a, path: /a.pem }\n"));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "service.secrets.a.path",
        "own directory"
    ));
    let (_d, cfg) = load_str(&with(
        "",
        "    a: { secret: a, path: /s/a.pem }\n    b: { secret: b, path: /s/b.pem }\n",
    ));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "service.secrets.b.path",
        "already holds"
    ));
    // Env var names are only required for environment variables.
    let (_d, cfg) = load_str(&with("", "    my-file: { secret: a, path: /s/a.pem }\n"));
    resolve_ok(&cfg, "dev");
    let (_d, cfg) = load_str(&with("", "    my-env: { secret: a }\n"));
    assert!(!resolve_err(&cfg, "dev").is_empty());
    // Unknown managed secret reference.
    let (_d, cfg) = load_str(&with("", "    X: { secret: \"${secrets.nope}\" }\n"));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "service.secrets.X.secret",
        "unknown variable"
    ));
    // Managed secrets are created in the deployment project.
    let (_d, cfg) = load_str(&with(
        "secrets:\n  x:\n    name: projects/p/secrets/x\n",
        "",
    ));
    assert!(has_error(
        &resolve_err(&cfg, "dev"),
        "secrets.x.name",
        "secret ID"
    ));
}

#[test]
fn sidecars_resolve_validate_and_override() {
    let with = |sidecars: &str, stage: &str| {
        FULL.replace(
            "  public: false\n",
            &format!("  public: false\n  volumes:\n    cache: {{ bucket: my-cache, mount_path: /mnt/cache }}\n  sidecars:\n{sidecars}"),
        )
        .replace("  dev:\n    service:\n", &format!("  dev:\n    service:\n{stage}"))
    };
    let (_d, cfg) = load_str(&with(
        "    proxy:\n      image: \"envoyproxy/envoy:v1.31.0\"\n      cpu: 0.5\n      memory: 256Mi\n      args: [\"-c\", \"/etc/envoy/${stage}.yaml\"]\n      env: { LOG_LEVEL: debug }\n      secrets: { TOKEN: { secret: proxy-token } }\n      health_check: { port: 9901, path: /ready }\n      volumes: { cache: /cache }\n    sql:\n      image: \"gcr.io/cloud-sql-connectors/cloud-sql-proxy:2.14.0\"\n      health_check: { port: 5432 }\n      start_before_app: false\n",
        "",
    ));
    let d = resolve_ok(&cfg, "dev").deployments[0].clone();
    let p = &d.service.sidecars["proxy"];
    assert_eq!((p.cpu.as_str(), p.memory.as_str()), ("500m", "256Mi"));
    assert_eq!(p.args, ["-c", "/etc/envoy/dev.yaml"], "interpolated");
    assert!(p.start_before_app, "default: before the app");
    assert!(p.secrets["TOKEN"].pin_latest);
    assert_eq!(
        p.health_check.as_ref().unwrap().path.as_deref(),
        Some("/ready")
    );
    let sql = &d.service.sidecars["sql"];
    assert_eq!(
        (sql.cpu.as_str(), sql.memory.as_str()),
        ("1", "512Mi"),
        "defaults"
    );
    assert!(!sql.start_before_app);
    assert_eq!(sql.health_check.as_ref().unwrap().path, None, "TCP check");
    // The runtime account can read the sidecar's secret.
    assert!(crate::provision::pre_steps(&d).iter().any(|s| {
        s.describe(&d)
            .contains("secretAccessor on secret projects/my-gcp-project/secrets/proxy-token")
    }));

    // A stage removes a sidecar with null.
    let (_d, cfg) = load_str(&with(
        "    sql: { image: \"gcr.io/cloud-sql-connectors/cloud-sql-proxy:2.14.0\" }\n",
        "      sidecars: { sql: null }\n",
    ));
    assert!(
        resolve_ok(&cfg, "dev").deployments[0]
            .clone()
            .service
            .sidecars
            .is_empty()
    );
    assert_eq!(
        resolve_ok(&cfg, "prod").deployments[0]
            .clone()
            .service
            .sidecars
            .len(),
        1
    );

    let err = |sc: &str, path: &str, needle: &str| {
        let (_d, cfg) = load_str(&with(sc, ""));
        let errors = resolve_err(&cfg, "dev");
        assert!(
            has_error(&errors, path, needle),
            "{path}: {needle}: {errors:#?}"
        );
    };
    err(
        "    app: { image: nginx }\n",
        "service.sidecars.app",
        "reserved",
    );
    err(
        "    Bad_Name: { image: nginx }\n",
        "service.sidecars.Bad_Name",
        "container name",
    );
    err(
        "    p: { image: nginx, health_check: { port: 8080 } }\n",
        "service.sidecars.p.health_check.port",
        "application's port",
    );
    err(
        "    p: { image: nginx, volumes: { nope: /x } }\n",
        "service.sidecars.p.volumes.nope",
        "no volume",
    );
    err(
        "    p: { image: nginx, secrets: { T: { secret: s, path: /s/t } } }\n",
        "service.sidecars.p.secrets.T.path",
        "environment variables only",
    );
    let many: String = (0..10)
        .map(|i| format!("    s{i}: {{ image: nginx }}\n"))
        .collect();
    err(&many, "service.sidecars", "at most 10");
}

/// FULL with extra `service:` lines (indented under `service:`).
fn full_with(service_extra: &str) -> String {
    FULL.replacen(
        "  service_account: runtime@my-gcp-project.iam.gserviceaccount.com\n",
        &format!(
            "  service_account: runtime@my-gcp-project.iam.gserviceaccount.com\n{service_extra}"
        ),
        1,
    )
}

#[test]
fn networking_billing_and_cloud_sql_resolve() {
    let (_d, cfg) = load_str(&full_with(
        r#"  billing: instance-based
  startup_cpu_boost: true
  execution_environment: gen2
  vpc:
    network: projects/host-project/global/networks/shared
    subnet: projects/host-project/regions/europe-west1/subnetworks/run
    egress: all-traffic
    network_tags: [run-egress]
  cloud_sql: [db, other-project:europe-west4:reports]
  custom_audiences: [https://api.example.com]
"#,
    ));
    let s = resolve_ok(&cfg, "dev").deployments[0].clone().service;
    assert_eq!(s.billing, "instance-based");
    assert!(s.startup_cpu_boost);
    assert_eq!(s.execution_environment.as_deref(), Some("gen2"));
    let vpc = s.vpc.unwrap();
    assert_eq!(vpc.egress, "all-traffic");
    assert_eq!(vpc.network_tags, ["run-egress"]);
    assert_eq!(
        s.cloud_sql,
        [
            "my-gcp-project:europe-west1:db",
            "other-project:europe-west4:reports"
        ],
        "an instance name alone is in the deployment project and region"
    );
    assert_eq!(s.custom_audiences, ["https://api.example.com"]);
    let client = |p: &str| RoleBinding {
        role: CLOUD_SQL_CLIENT_ROLE.into(),
        target: RoleTarget::Project { project: p.into() },
    };
    assert!(s.identity.roles.contains(&client("my-gcp-project")));
    assert!(s.identity.roles.contains(&client("other-project")));
}

#[test]
fn networking_defaults_leave_cloud_run_defaults() {
    let (_d, cfg) = load_str(FULL);
    let s = resolve_ok(&cfg, "dev").deployments[0].clone().service;
    assert_eq!(s.billing, "request-based");
    assert!(!s.startup_cpu_boost);
    assert_eq!(s.execution_environment, None);
    assert!(s.vpc.is_none() && s.cloud_sql.is_empty() && s.custom_audiences.is_empty());
}

#[test]
fn billing_and_execution_environment_follow_cloud_run_rules() {
    let (_d, cfg) = load_str(
        &full_with("  billing: instance-based\n  memory: 256Mi\n").replace("  memory: 512Mi\n", ""),
    );
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(&e, "service.billing", "512Mi"), "{e:#?}");

    let (_d, cfg) = load_str(
        &FULL
            .replace("  cpu: \"1\"\n", "  cpu: \"0.5\"\n")
            .replace("  memory: 512Mi\n", "  memory: 256Mi\n")
            .replace(
                "  service_account: runtime@",
                "  execution_environment: gen2\n  billing: instance-based\n  service_account: runtime@",
            ),
    );
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.concurrency", "concurrency: 1"),
        "{e:#?}"
    );
    assert!(has_error(&e, "service.billing", "at least 1 CPU"), "{e:#?}");
    assert!(
        has_error(&e, "service.execution_environment", "gen1"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.execution_environment", "512Mi"),
        "{e:#?}"
    );

    let (_d, cfg) = load_str(&full_with(
        "  execution_environment: gen1\n  volumes:\n    data:\n      bucket: my-bucket\n      mount_path: /data\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.execution_environment", "gen2"),
        "{e:#?}"
    );

    let (_d, cfg) = load_str(&full_with(
        "  execution_environment: gen3\n  billing: always\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(
        &e,
        "service.execution_environment",
        "`gen1` or `gen2`"
    ));
    assert!(has_error(
        &e,
        "service.billing",
        "`request-based` or `instance-based`"
    ));
}

#[test]
fn vpc_cloud_sql_and_audiences_are_validated() {
    let (_d, cfg) = load_str(&full_with(
        r#"  vpc:
    network: Bad_Name
    subnet: projects/host-project/regions/us-central1/subnetworks/run
    egress: everything
    network_tags: [Not-Valid]
  cloud_sql: ["my-gcp-project:db"]
  custom_audiences: ["has space"]
  volumes:
    cloudsql:
      bucket: my-bucket
      mount_path: /cloudsql
"#,
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.vpc.network", "not a valid network name"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.vpc.subnet", "service region `europe-west1`"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.vpc.egress", "private-ranges-only"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.vpc.network_tags", "network tag"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.cloud_sql", "PROJECT:REGION:INSTANCE"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.custom_audiences", "without spaces"),
        "{e:#?}"
    );

    // A valid connection with a clashing volume name and mount path.
    let (_d, cfg) = load_str(&full_with(
        "  cloud_sql: [db]\n  volumes:\n    cloudsql:\n      bucket: my-bucket\n      mount_path: /cloudsql\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.volumes.cloudsql", "reserved"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.volumes.cloudsql.mount_path", "Cloud SQL"),
        "{e:#?}"
    );
}

#[test]
fn a_stage_vpc_block_replaces_the_inherited_one() {
    let yaml = full_with(
        "  vpc:\n    network: default\n    subnet: default\n    network_tags: [a]\n",
    )
    .replace(
        "  prod:\n    service:\n      min_instances: 1\n",
        "  prod:\n    service:\n      min_instances: 1\n      vpc:\n        network: prod-net\n        subnet: prod-subnet\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let dev = resolve_ok(&cfg, "dev").deployments[0]
        .clone()
        .service
        .vpc
        .unwrap();
    assert_eq!(
        (dev.network.as_str(), dev.network_tags.len()),
        ("projects/my-gcp-project/global/networks/default", 1),
        "a name alone is in the deployment project"
    );
    assert_eq!(
        dev.subnet,
        "projects/my-gcp-project/regions/europe-west1/subnetworks/default"
    );
    let prod = resolve_ok(&cfg, "prod").deployments[0]
        .clone()
        .service
        .vpc
        .unwrap();
    assert_eq!(
        prod.network,
        "projects/my-gcp-project/global/networks/prod-net"
    );
    assert!(
        prod.network_tags.is_empty(),
        "the stage block replaces, not merges"
    );
    assert_eq!(prod.egress, "private-ranges-only");
}

#[test]
fn sandboxes_run_on_gen2() {
    let (_d, cfg) = load_str(&full_with("  sandbox: true\n"));
    let s = resolve_ok(&cfg, "dev").deployments[0].clone().service;
    assert!(s.sandbox);
    assert_eq!(
        s.execution_environment.as_deref(),
        Some("gen2"),
        "set, so the plan shows it"
    );

    let (_d, cfg) = load_str(&full_with("  sandbox: false\n"));
    let s = resolve_ok(&cfg, "dev").deployments[0].clone().service;
    assert!(!s.sandbox && s.execution_environment.is_none());

    let (_d, cfg) = load_str(&full_with(
        "  sandbox: true\n  execution_environment: gen1\n",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "service.execution_environment", "sandboxes need gen2"),
        "{e:#?}"
    );

    let (_d, cfg) = load_str(
        &full_with("  sandbox: true\n")
            .replace("  cpu: \"1\"\n", "  cpu: \"0.5\"\n  concurrency: 1\n")
            .replace("  concurrency: 80\n", "")
            .replace("  memory: 512Mi\n", "  memory: 256Mi\n"),
    );
    let e = resolve_err(&cfg, "dev");
    assert!(has_error(&e, "service.sandbox", "512Mi"), "{e:#?}");
    assert!(has_error(&e, "service.sandbox", "at least 1 CPU"), "{e:#?}");
}

const MULTI: &str = r#"
version: 1
app: shop
provider:
  project: my-gcp-project
  region: europe-west1
  artifact_repository: applications
  source_bucket: my-gcp-build-sources
  build_service_account: builds@my-gcp-project.iam.gserviceaccount.com
defaults:
  service_account: runtime@my-gcp-project.iam.gserviceaccount.com
  memory: 1Gi
  env:
    LOG_LEVEL: info
    SHARED: "1"
service:
  source: .
services:
  web:
    source: web
    env:
      SHARED: null
jobs:
  migrate:
    source: .
    command: [python, manage.py, migrate]
    max_retries: 1
schedules:
  nightly:
    schedule: "0 3 * * *"
    job: migrate
  warm:
    schedule: "*/10 * * * *"
    service: web
    path: /warm
stages:
  dev:
    services:
      web: null
    schedules:
      warm: null
  prod:
    defaults:
      memory: 2Gi
      env:
        LOG_LEVEL: warning
    services:
      web:
        min_instances: 1
    jobs:
      migrate:
        tasks: 4
"#;

/// MULTI, with a `web` folder holding a Dockerfile.
fn load_multi(yaml: &str) -> (tempfile::TempDir, LoadedConfig) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::create_dir(dir.path().join("web")).unwrap();
    fs::write(dir.path().join("web/Dockerfile"), "FROM scratch\n").unwrap();
    let path = dir.path().join("runway.yaml");
    fs::write(&path, yaml).unwrap();
    let cfg = load(&path).unwrap();
    (dir, cfg)
}

#[test]
fn a_file_with_only_a_service_resolves_as_before() {
    let (_d, cfg) = load_str(FULL);
    let r = resolve_ok(&cfg, "dev");
    assert_eq!(r.deployments.len(), 1);
    assert!(r.schedules.is_empty() && r.scheduler.is_none());
    let d = &r.deployments[0];
    assert_eq!(
        (d.key.as_deref(), d.service_id.as_str()),
        (None, "hello-api-dev")
    );
    assert_eq!(d.kind, WorkloadKind::Service);
    assert!(
        !d.labels().contains_key(naming::LABEL_NAME),
        "no new label: it would change the revision template of deployed services"
    );
    assert_eq!(
        d.image_package(),
        "hello-api",
        "images stay where they were"
    );
    assert!(std::ptr::eq(r.holder(), d));
}

#[test]
fn services_jobs_and_schedules_resolve_with_layers() {
    let (_d, cfg) = load_multi(MULTI);
    let r = resolve_ok(&cfg, "prod");
    let ids: Vec<&str> = r
        .deployments
        .iter()
        .map(|d| d.service_id.as_str())
        .collect();
    assert_eq!(ids, ["shop-prod", "shop-web-prod", "shop-migrate-prod"]);
    let (main, web, job) = (&r.deployments[0], &r.deployments[1], &r.deployments[2]);
    // defaults < stage defaults < the workload < its stage block
    assert_eq!(main.service.memory, "2Gi");
    assert_eq!(main.service.env["LOG_LEVEL"], "warning");
    assert_eq!(
        main.service.service_account,
        "runtime@my-gcp-project.iam.gserviceaccount.com"
    );
    assert_eq!(web.service.min_instances, 1);
    assert!(
        !web.service.env.contains_key("SHARED"),
        "null removes an inherited key"
    );
    assert_eq!(web.labels()[naming::LABEL_NAME], "web");
    assert_eq!(web.image_package(), "shop-web");
    assert_eq!(
        job.kind,
        WorkloadKind::Job(JobSettings {
            tasks: 4,
            parallelism: 0,
            max_retries: 1
        })
    );
    assert_eq!(job.service.timeout_seconds, DEFAULT_JOB_TIMEOUT_SECONDS);
    assert_eq!(job.service.command, ["python", "manage.py", "migrate"]);
    assert_eq!(
        job.service.memory, "2Gi",
        "jobs inherit the defaults they have"
    );
    // The job builds what the main service builds: one image, the service's.
    assert!(std::ptr::eq(r.build_owner(job), main));
    assert!(std::ptr::eq(r.build_owner(web), web));
    assert!(std::ptr::eq(r.holder(), main));

    assert_eq!(r.schedules.len(), 2);
    let nightly = &r.schedules[0];
    assert_eq!(nightly.id, "shop-nightly-prod");
    assert_eq!(nightly.time_zone, "Etc/UTC");
    assert_eq!(nightly.target.resource_id(), "shop-migrate-prod");
    let ScheduleTarget::Service { path, method, .. } = &r.schedules[1].target else {
        panic!("warm calls a service");
    };
    assert_eq!((path.as_str(), method.as_str()), ("/warm", "POST"));
    let sc = r.scheduler.as_ref().unwrap();
    assert_eq!(
        sc.service_account,
        "shop-prod-sched@my-gcp-project.iam.gserviceaccount.com"
    );
    assert!(sc.create, "runway creates the default account");
    assert_eq!(sc.region, "europe-west1");
}

#[test]
fn a_stage_can_drop_a_service_and_a_schedule() {
    let (_d, cfg) = load_multi(MULTI);
    let r = resolve_ok(&cfg, "dev");
    let ids: Vec<&str> = r
        .deployments
        .iter()
        .map(|d| d.service_id.as_str())
        .collect();
    assert_eq!(ids, ["shop-dev", "shop-migrate-dev"]);
    assert_eq!(r.schedules.len(), 1);
}

#[test]
fn jobs_take_only_job_settings_from_defaults() {
    let yaml = MULTI.replace(
        "  memory: 1Gi\n",
        "  memory: 1Gi\n  public: true\n  timeout_seconds: 30\n  iap: {members: [group:team@example.com]}\n",
    );
    let (_d, cfg) = load_multi(&yaml);
    let r = resolve_ok(&cfg, "prod");
    let job = r.jobs().next().unwrap();
    assert!(!job.service.public && !job.service.iap.enabled);
    assert_eq!(
        job.service.timeout_seconds, 600,
        "a request timeout is not a task timeout"
    );
    assert!(
        r.services()
            .all(|s| s.service.public && s.service.iap.enabled)
    );
}

#[test]
fn names_and_schedules_are_validated() {
    let yaml = MULTI
        .replace(
            "  web:\n    source: web\n",
            "  Web_1:\n    source: web\n  shop:\n    source: web\n  migrate:\n    source: web\n",
        )
        .replace(
            "    schedule: \"0 3 * * *\"\n    job: migrate\n",
            "    schedule: \"every day\"\n    time_zone: Paris\n    job: missing\n",
        )
        .replace(
            "    service: web\n    path: /warm\n",
            "    service: web\n    job: migrate\n",
        );
    let (_d, cfg) = load_multi(&yaml);
    let e = resolve_err(&cfg, "prod");
    assert!(has_error(&e, "services.Web_1", "lowercase"), "{e:#?}");
    assert!(has_error(&e, "services.shop", "app name"), "{e:#?}");
    assert!(
        has_error(&e, "jobs.migrate", "also a service name"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "schedules.nightly.schedule", "5 fields"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "schedules.nightly.time_zone", "IANA"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "schedules.nightly.job", "not a job"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "schedules.warm", "exactly one target"),
        "{e:#?}"
    );

    let long = MULTI
        .replace(
            "  migrate:\n    source: .\n",
            "  a-very-long-job-name-for-limits:\n    source: .\n",
        )
        .replace(
            "    job: migrate\n",
            "    job: a-very-long-job-name-for-limits\n",
        )
        .replace("      migrate:\n        tasks: 4\n", "");
    let (_d, cfg) =
        load_multi(&long.replace("app: shop", "app: shop-with-a-much-longer-application-name"));
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "jobs.a-very-long-job-name-for-limits", "63 characters"),
        "{e:#?}"
    );
}

#[test]
fn image_override_targets_one_workload() {
    let (_d, cfg) = load_multi(MULTI);
    let image = Some("europe-west1-docker.pkg.dev/my-gcp-project/applications/web:1".to_string());
    let e = resolve(
        &cfg,
        "prod",
        &Overrides {
            image: image.clone(),
            target: None,
        },
    )
    .unwrap_err();
    assert!(has_error(&e.errors, "--image", "--only"), "{:#?}", e.errors);
    let r = resolve(
        &cfg,
        "prod",
        &Overrides {
            image,
            target: Some("web".into()),
        },
    )
    .unwrap();
    let kinds: Vec<bool> = r
        .deployments
        .iter()
        .map(|d| matches!(d.artifact, Artifact::Image { .. }))
        .collect();
    assert_eq!(kinds, [false, true, false]);
}

#[test]
fn only_selects_by_name_or_build_folder() {
    let (dir, cfg) = load_multi(MULTI);
    let r = resolve_ok(&cfg, "prod");
    let ids = |only: &[&str]| -> Vec<String> {
        let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
        r.select(&only)
            .unwrap()
            .iter()
            .map(|d| d.service_id.clone())
            .collect()
    };
    assert_eq!(
        ids(&["shop", "migrate"]),
        ["shop-prod", "shop-migrate-prod"]
    );
    let root = dir.path().to_str().unwrap();
    assert_eq!(
        ids(&[&format!("{root}/web/src/app.py")]),
        ["shop-web-prod"],
        "not the root service too"
    );
    assert_eq!(
        ids(&[&format!("{root}/lib/x.py")]),
        ["shop-prod", "shop-migrate-prod"],
        "a path outside every app folder: what builds from the root"
    );
    assert!(r.select(&["nope".into()]).is_err());
}

#[test]
fn jobs_need_one_cpu_and_512mi() {
    let yaml = MULTI.replace(
        "    command: [python, manage.py, migrate]\n",
        "    command: [python, manage.py, migrate]\n    cpu: \"0.5\"\n    memory: 256Mi\n",
    );
    let (_d, cfg) = load_multi(&yaml);
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "jobs.migrate.cpu", "at least 1 CPU"),
        "{e:#?}"
    );
    assert!(has_error(&e, "jobs.migrate.memory", "512Mi"), "{e:#?}");
}

#[test]
fn the_scheduler_region_outlives_the_schedules() {
    let yaml = MULTI.replace(
        "schedules:\n  nightly:",
        "scheduler: {region: us-central1}\nschedules:\n  nightly:",
    );
    let (_d, cfg) = load_multi(&yaml);
    let r = resolve_ok(&cfg, "prod");
    assert_eq!(r.scheduler.as_ref().unwrap().region, "us-central1");
    // dev drops `warm`; without any schedule the region is still known.
    let none = yaml.replace(
        "    schedules:\n      warm: null\n",
        "    schedules:\n      warm: null\n      nightly: null\n",
    );
    let (_d, cfg) = load_multi(&none);
    let r = resolve_ok(&cfg, "dev");
    assert!(r.schedules.is_empty());
    assert!(
        r.deployments
            .iter()
            .all(|d| d.scheduler_region == "us-central1")
    );
    let (_d, cfg) = load_str(FULL);
    assert_eq!(
        resolve_ok(&cfg, "dev").first().scheduler_region,
        "europe-west1"
    );
}

#[test]
fn release_repositories_are_global_or_per_stage() {
    let yaml = FULL
        .replace(
            "stages:\n",
            "release:\n  repository: {repository: releases}\nstages:\n  staging:\n    release: {flag: tag-rc}\n",
        )
        .replace(
            "  prod:\n    service:\n",
            "  prod:\n    release:\n      flag: tag\n      repository: {project: my-prod-project, location: europe-west4, repository: prod-releases}\n    service:\n",
        );
    let (_d, cfg) = load_str(&yaml);
    let dev = resolve_ok(&cfg, "dev").first().release.clone();
    assert_eq!(dev.flag, None);
    assert_eq!(
        dev.repository,
        Some(ReleaseRepository {
            project: "my-gcp-project".into(),
            location: "europe-west1".into(),
            repository: "releases".into(),
            package: None,
        }),
        "the global one, in the deployment project and the build location"
    );
    let prod = resolve_ok(&cfg, "prod").first().release.clone();
    assert_eq!(prod.flag, Some(ReleaseFlag::Tag));
    assert_eq!(prod.repository.unwrap().project, "my-prod-project");
    assert_eq!(cfg.release_stages(ReleaseFlag::TagRc), ["staging"]);
    assert_eq!(cfg.release_stages(ReleaseFlag::Tag), ["prod"]);

    // Without a release block: as before.
    let (_d, cfg) = load_str(FULL);
    assert_eq!(
        resolve_ok(&cfg, "dev").first().release,
        ReleaseSettings::default()
    );
}

#[test]
fn release_settings_are_validated() {
    let yaml = FULL
        .replace(
            "stages:\n",
            "release:\n  flag: tag\n  repository: {repository: Bad_Repo}\nstages:\n",
        )
        .replace(
            "  dev:\n    service:\n",
            "  dev:\n    release: {flag: release}\n    service:\n",
        );
    let (_d, cfg) = load_str(&yaml);
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "release.flag", "stages.<name>.release.flag"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "stages.dev.release.flag", "`tag` or `tag-rc`"),
        "{e:#?}"
    );
    assert!(has_error(&e, "release.repository.repository", ""), "{e:#?}");
}

#[test]
fn a_release_repository_can_name_the_image_path() {
    let yaml = FULL.replace(
        "stages:\n",
        "release:\n  repository:\n    project: plat-artfcs-registry-prod-63a2\n    repository: docker-releases-plat\n    package: mr-terraform-agent/agent\nstages:\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let r = resolve_ok(&cfg, "prod");
    let t = crate::commands::release::target(r.first()).unwrap();
    assert_eq!(
        t.image(),
        "europe-west1-docker.pkg.dev/plat-artfcs-registry-prod-63a2/docker-releases-plat/mr-terraform-agent/agent"
    );
    assert_eq!(
        r.first().image_package(),
        "hello-api",
        "the build repository keeps its names"
    );

    // A stage's repository replaces the global one, package included.
    let (_d, cfg) = load_str(&yaml.replace(
        "  prod:\n    service:\n",
        "  prod:\n    release: {repository: {repository: prod-releases}}\n    service:\n",
    ));
    let t = crate::commands::release::target(resolve_ok(&cfg, "prod").first()).unwrap();
    assert_eq!(
        t.image(),
        "europe-west1-docker.pkg.dev/my-gcp-project/prod-releases/hello-api"
    );

    // A path that is not an image path, reported where it is written.
    let (_d, cfg) = load_str(&yaml.replace(
        "package: mr-terraform-agent/agent",
        "package: europe-west1-docker.pkg.dev/p/r/agent:1.0.0",
    ));
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "release.repository.package", "not a full image name"),
        "{e:#?}"
    );
}

#[test]
fn builds_can_go_to_another_project_and_path_per_stage() {
    let yaml = FULL
        .replace(
            "  artifact_repository: applications\n",
            "  artifact_repository: applications\n  artifact_project: my-registry-project\n  artifact_package: team/hello\n  push_service_account: ci@my-ci-project.iam.gserviceaccount.com\n",
        )
        .replace(
            "  prod:\n    service:\n",
            "  prod:\n    provider: {artifact_repository: docker-prod, artifact_project: my-prod-registry}\n    service:\n",
        );
    let (_d, cfg) = load_str(&yaml);
    let dev = resolve_ok(&cfg, "dev");
    let d = dev.first();
    assert_eq!(
        d.build_image().as_deref(),
        Some("europe-west1-docker.pkg.dev/my-registry-project/applications/team/hello")
    );
    assert_eq!(
        d.image_package(),
        "hello-api",
        "runway's own name is unchanged"
    );
    assert_eq!(
        d.push_service_account.as_deref(),
        Some("ci@my-ci-project.iam.gserviceaccount.com")
    );
    let t = crate::commands::release::target(d).unwrap();
    assert_eq!(
        t.image(),
        d.build_image().unwrap(),
        "without a release repository, releases are tagged where builds go"
    );
    let prod = resolve_ok(&cfg, "prod");
    assert_eq!(
        prod.first().build_image().as_deref(),
        Some("europe-west1-docker.pkg.dev/my-prod-registry/docker-prod/team/hello")
    );

    // Without them, as before: the deployment project, runway's names.
    let (_d, cfg) = load_str(FULL);
    let d = resolve_ok(&cfg, "dev").first().clone();
    assert_eq!(
        d.build_image().as_deref(),
        Some("europe-west1-docker.pkg.dev/my-gcp-project/applications/hello-api")
    );
    assert_eq!(d.push_service_account, None);
    assert_eq!(d.promote, None);

    let bad = yaml
        .replace(
            "artifact_project: my-registry-project",
            "artifact_project: My_Project",
        )
        .replace("team/hello", "team//hello")
        .replace("ci@my-ci-project.iam.gserviceaccount.com", "not-an-email");
    let (_d, cfg) = load_str(&bad);
    let e = resolve_err(&cfg, "dev");
    for path in [
        "provider.artifact_project",
        "provider.artifact_package",
        "provider.push_service_account",
    ] {
        assert!(has_error(&e, path, ""), "{path}: {e:#?}");
    }
}

#[test]
fn a_stage_promotes_from_another_one() {
    let stages = |uat: &str, prod: &str| {
        FULL.replace(
            "stages:\n  dev:\n",
            &format!("stages:\n  uat:\n{uat}  dev:\n"),
        )
        .replace(
            "  prod:\n    service:\n",
            &format!("  prod:\n{prod}    service:\n"),
        )
    };
    let (_d, cfg) = load_str(&stages(
        "    promote: {from: dev}\n",
        "    promote: {from: uat}\n",
    ));
    assert_eq!(
        resolve_ok(&cfg, "uat").first().promote.as_deref(),
        Some("dev")
    );
    assert_eq!(
        resolve_ok(&cfg, "prod").first().promote.as_deref(),
        Some("uat")
    );
    assert_eq!(resolve_ok(&cfg, "dev").first().promote, None, "dev builds");
    let matching =
        |r: &Resolved| matches!(&r.first().artifact, Artifact::Promote(p) if p.match_commit);
    assert!(
        !matching(&resolve_ok(&cfg, "prod")),
        "by default, what uat serves"
    );

    // Matching the commit being deployed.
    let (_d, cfg) = load_str(&stages(
        "    promote: {from: dev}\n",
        "    promote: {from: uat, commit: checkout}\n",
    ));
    assert!(matching(&resolve_ok(&cfg, "prod")));
    let (_d, cfg) = load_str(&stages(
        "    promote: {from: dev}\n",
        "    promote: {from: uat, commit: latest}\n",
    ));
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "stages.prod.promote.commit", "must be `checkout`"),
        "{e:#?}"
    );

    // Mistakes, each reported where it is written.
    let cases = [
        (
            "    promote: {from: staging}\n",
            "",
            "uat",
            "not a stage of this file",
        ),
        ("    promote: {from: uat}\n", "", "uat", "itself"),
        (
            "    promote: {from: prod}\n",
            "    promote: {from: uat}\n",
            "uat",
            "uat -> prod -> uat",
        ),
    ];
    for (uat, prod, stage, needle) in cases {
        let (_d, cfg) = load_str(&stages(uat, prod));
        let e = resolve_err(&cfg, stage);
        assert!(
            has_error(&e, &format!("stages.{stage}.promote.from"), needle),
            "{needle}: {e:#?}"
        );
    }
    let (_d, cfg) = load_str(&stages(
        "    release: {flag: tag-rc}\n",
        "    promote: {from: uat}\n    release: {flag: tag, from: uat}\n",
    ));
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "stages.prod.release.from", "remove `release.from`"),
        "{e:#?}"
    );
}

#[test]
fn the_image_source_is_decided_once_per_workload() {
    // A promoting stage needs only the repository its copies go to.
    let yaml = MULTI
        .replace(
            "  source_bucket: my-gcp-build-sources\n  build_service_account: builds@my-gcp-project.iam.gserviceaccount.com\n",
            "",
        )
        .replace("  dev:\n", "  dev:\n    promote: {from: prod}\n");
    let (_d, cfg) = load_multi(&yaml);
    let dev = resolve_ok(&cfg, "dev");
    for d in &dev.deployments {
        let Artifact::Promote(p) = &d.artifact else {
            panic!("{} is promoted: {:?}", d.what(), d.artifact)
        };
        assert_eq!(p.from, "prod");
        assert_eq!(p.artifact_repository, "applications");
    }
    // Each takes what its own counterpart serves, even when they would
    // share a build here: they may not share one in the source stage.
    let (main, job) = (&dev.deployments[0], &dev.deployments[1]);
    assert!(std::ptr::eq(dev.build_owner(job), job));
    assert_ne!(main.build_key(), job.build_key());
    // prod builds, so it still needs the build settings.
    let e = resolve_err(&cfg, "prod");
    assert!(has_error(&e, "provider.source_bucket", ""), "{e:#?}");

    // A configured image wins over the promotion, in every deploy path.
    let with_image = yaml.replace(
        "    promote: {from: prod}\n",
        "    promote: {from: prod}\n    jobs:\n      migrate: {image: \"europe-west1-docker.pkg.dev/p/apps/tool:1\"}\n",
    );
    let (_d, cfg) = load_multi(&with_image);
    let dev = resolve_ok(&cfg, "dev");
    assert!(matches!(dev.deployments[0].artifact, Artifact::Promote(_)));
    assert!(matches!(
        dev.deployments[1].artifact,
        Artifact::Image { .. }
    ));
    let o = Overrides {
        image: Some(format!("nginx@sha256:{}", "b".repeat(64))),
        target: Some("shop".into()),
    };
    let (_d, cfg) = load_multi(&yaml);
    let r = resolve(&cfg, "dev", &o).unwrap();
    assert!(
        matches!(r.deployments[0].artifact, Artifact::Image { ref origin, .. } if origin == "`--image`"),
        "--image targets the main service and wins: {:?}",
        r.deployments[0].artifact
    );
}

#[test]
fn a_build_package_names_one_image() {
    let yaml = MULTI.replace(
        "  artifact_repository: applications\n",
        "  artifact_repository: applications\n  artifact_package: shop/app\n",
    );
    let (_d, cfg) = load_multi(&yaml);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "provider.artifact_package",
            "builds 2 (service, service web)"
        ),
        "{e:#?}"
    );
    resolve_ok(&cfg, "dev");
}

#[test]
fn a_release_package_names_one_image() {
    let yaml = MULTI.replace(
        "\ndefaults:\n",
        "\nrelease:\n  repository: {repository: releases, package: shop/app}\ndefaults:\n",
    );
    let (_d, cfg) = load_multi(&yaml);
    // prod builds two images (the main service and its job share one).
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "release.repository.package",
            "stage `prod` builds 2 (service, service web)"
        ),
        "{e:#?}"
    );
    // dev leaves `web` out: one image, published for the service and the job.
    let r = resolve_ok(&cfg, "dev");
    for d in &r.deployments {
        let t = crate::commands::release::target(r.build_owner(d)).unwrap();
        assert_eq!(
            t.image(),
            "europe-west1-docker.pkg.dev/my-gcp-project/releases/shop/app",
            "{}",
            d.what()
        );
    }
}

#[test]
fn a_release_stage_can_name_its_candidate_stage() {
    let base = FULL.replace(
        "stages:\n",
        "stages:\n  staging:\n    release: {flag: tag-rc}\n  qa: {}\n",
    );
    let ok = base.replace(
        "  prod:\n    service:\n",
        "  prod:\n    release: {flag: tag, from: staging}\n    service:\n",
    );
    let (_d, cfg) = load_str(&ok);
    assert_eq!(
        resolve_ok(&cfg, "prod").first().release.from.as_deref(),
        Some("staging")
    );

    let bad = base
        .replace(
            "  prod:\n    service:\n",
            "  prod:\n    release: {flag: tag, from: qa}\n    service:\n",
        )
        .replace(
            "  dev:\n    service:\n",
            "  dev:\n    release: {from: staging}\n    service:\n",
        );
    let (_d, cfg) = load_str(&bad);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "stages.prod.release.from", "`qa` is not a stage with"),
        "{e:#?}"
    );
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(
            &e,
            "stages.dev.release.from",
            "only for a stage with `flag: tag`"
        ),
        "{e:#?}"
    );
}

const DOMAINS_BASE: &str = r#"
version: 1
app: shop
provider: {project: my-gcp-project, region: europe-west1}
defaults:
  image: europe-west1-docker.pkg.dev/my-gcp-project/apps/shop:1
  service_account: rt@my-gcp-project.iam.gserviceaccount.com
"#;

fn domains_cfg(tail: &str) -> (tempfile::TempDir, LoadedConfig) {
    load_str(&format!(
        "{DOMAINS_BASE}{tail}\nstages: {{prod: {{}}, dev: {{}}}}\n"
    ))
}

#[test]
fn custom_domains_resolve_per_service_and_per_stage() {
    let (_d, cfg) = domains_cfg(
        r#"
domains:
  dns: {zone: example-com, project: my-dns-project}
service:
  domains: [Shop.Example.com, Example.com/API/*, my-shop.cloud.run]
  preview_domain: "*.preview.example.com"
"#,
    );
    let r = resolve_ok(&cfg, "prod");
    let d = r.first();
    assert_eq!(d.domains.mode, DomainMode::LoadBalancer);
    assert_eq!(
        d.domains.dns,
        Some(DnsZone {
            zone: "example-com".into(),
            project: "my-dns-project".into()
        })
    );
    let shown: Vec<String> = d.service.domains.iter().map(|e| e.to_string()).collect();
    assert_eq!(
        shown,
        ["shop.example.com", "example.com/API/*", "my-shop.cloud.run"]
    );
    assert!(d.service.domains[2].is_cloud_run_url());
    assert_eq!(
        d.service.preview_domain.as_deref(),
        Some("*.preview.example.com")
    );
    assert!(
        !crate::commands::plan::is_single(&r),
        "a stage with domains takes the stack path"
    );
}

#[test]
fn a_stage_domains_block_replaces_the_global_one() {
    let (_d, cfg) = load_str(&format!(
        "{DOMAINS_BASE}domains: {{mode: load-balancer}}\nservice: {{domains: [shop.example.com]}}\nstages:\n  prod: {{}}\n  dev:\n    domains:\n      mode: existing-load-balancer\n      load_balancer: {{url_map: shared-lb, address: 203.0.113.10}}\n"
    ));
    assert_eq!(resolve_ok(&cfg, "prod").first().domains.existing, None);
    let dev = resolve_ok(&cfg, "dev");
    let s = &dev.first().domains;
    assert_eq!(s.mode, DomainMode::ExistingLoadBalancer);
    let e = s.existing.as_ref().unwrap();
    assert_eq!(
        (e.url_map.as_str(), e.address.as_deref()),
        ("shared-lb", Some("203.0.113.10"))
    );
}

#[test]
fn custom_domain_mistakes_are_reported_with_their_path() {
    let (_d, cfg) = domains_cfg(
        r#"
service:
  domains: [not_a_host, example.com/a b, shop.cloud.run, example.com]
  preview_domain: preview.example.com
services:
  api:
    domains: [example.com]
"#,
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "service.domains", "is not a host name"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.domains", "is not a path prefix"),
        "{e:#?}"
    );
    assert!(has_error(&e, "service.domains", "6 to 63"), "{e:#?}");
    assert!(
        has_error(&e, "service.preview_domain", "must be a wildcard"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "services.api.domains", "is also a domain of service"),
        "{e:#?}"
    );
}

#[test]
fn domain_mappings_need_a_supported_region_and_whole_hosts() {
    let (_d, cfg) = load_str(
        &format!("{DOMAINS_BASE}domains: {{mode: domain-mapping}}\nservice:\n  domains: [example.com/api]\n  preview_domain: \"*.preview.example.com\"\nstages: {{prod: {{}}}}\n")
            .replace("europe-west1}", "europe-west3}"),
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "domains.mode", "not available in europe-west3"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.domains", "maps a whole host"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "service.preview_domain", "need a load balancer"),
        "{e:#?}"
    );
}

#[test]
fn an_existing_load_balancer_must_be_named() {
    let (_d, cfg) = domains_cfg(
        "domains: {mode: existing-load-balancer}\nservice: {domains: [shop.example.com]}",
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "domains.load_balancer", "needs `load_balancer"),
        "{e:#?}"
    );

    let (_d, cfg) = domains_cfg(
        "domains: {load_balancer: {url_map: shared, address: not-an-ip}, dns: {zone: Example.com}}\nservice: {domains: [shop.example.com]}",
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "domains.load_balancer",
            "only with `mode: existing-load-balancer`"
        ),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "domains.load_balancer.address", "not an IPv4 address"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "domains.dns.zone", "managed zone name"),
        "{e:#?}"
    );
}

#[test]
fn a_default_domain_is_for_services_not_jobs() {
    let (_d, cfg) = load_str(&format!(
        "{}  domains: [shop.example.com]\nservice: {{}}\njobs:\n  migrate: {{}}\nstages: {{prod: {{}}}}\n",
        DOMAINS_BASE.trim_start()
    ));
    let r = resolve_ok(&cfg, "prod");
    assert_eq!(r.services().next().unwrap().service.domains.len(), 1);
    assert!(
        r.jobs().next().unwrap().service.domains.is_empty(),
        "a default domain is for services"
    );
}

const WORKFLOWS: &str = r#"
version: 1
app: shop
provider: {project: my-gcp-project, region: europe-west1}
defaults:
  image: europe-west1-docker.pkg.dev/my-gcp-project/apps/shop:1
  service_account: shop-runtime@my-gcp-project.iam.gserviceaccount.com
service: {}
services:
  api: {}
jobs:
  export: {command: [python, export.py]}
workflow_defaults:
  env: {STAGE: "${stage}"}
workflows:
  nightly:
    source: workflows/nightly.yaml
    description: Nightly export
    env:
      API_URL: "${services.api.url}/v1"
      EXPORT_JOB: ${jobs.export.name}
    invokers: [group:data-team@example.com]
schedules:
  every-night: {schedule: "0 3 * * *", workflow: nightly, argument: '{"full": true}'}
stages:
  prod: {}
  dev:
    workflows:
      nightly:
        call_log_level: all-calls
        env: {STAGE: null}
"#;

const NIGHTLY: &str = r#"main:
  steps:
    - export:
        call: googleapis.run.v2.projects.locations.jobs.run
        args:
          name: ${sys.get_env("EXPORT_JOB")}
    - ping:
        call: http.get
        args:
          url: ${runway.services.shop.url}/health
          headers: {X-Project: "${runway.project}"}
"#;

/// [`load_str`] with workflow files (relative path, contents).
fn load_with_files(yaml: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, LoadedConfig) {
    let (dir, _) = load_str(yaml);
    for (p, text) in files {
        let path = dir.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let cfg = load(&dir.path().join("runway.yaml")).unwrap();
    (dir, cfg)
}

#[test]
fn a_workflow_gets_references_to_services_and_jobs() {
    let (_d, cfg) = load_with_files(WORKFLOWS, &[("workflows/nightly.yaml", NIGHTLY)]);
    let r = resolve_ok(&cfg, "prod");
    let w = &r.workflows[0];
    assert_eq!(
        (w.id.as_str(), w.region.as_str()),
        ("shop-nightly-prod", "europe-west1")
    );
    assert_eq!(w.description, "Nightly export");
    // The default account, shared by the stage's workflows and created by runway.
    assert_eq!(
        w.service_account,
        "shop-prod-wf@my-gcp-project.iam.gserviceaccount.com"
    );
    assert!(w.identity.create);
    // A service URL waits for deploy; a job's name is known now.
    assert_eq!(
        w.env["API_URL"],
        Template(vec![
            TemplatePart::ServiceUrl("shop-api-prod".into()),
            TemplatePart::Text("/v1".into())
        ])
    );
    assert_eq!(
        w.env["EXPORT_JOB"],
        Template::text("projects/my-gcp-project/locations/europe-west1/jobs/shop-export-prod")
    );
    assert_eq!(w.env["STAGE"], Template::text("prod"));
    // In the file, only `${runway.…}` is runway's.
    let url = |id: &str| Some(format!("https://{id}.a.run.app"));
    let source = w.source.render(&url).unwrap();
    assert!(
        source.contains(r#"name: ${sys.get_env("EXPORT_JOB")}"#),
        "{source}"
    );
    assert!(
        source.contains("url: https://shop-prod.a.run.app/health"),
        "{source}"
    );
    assert!(
        source.contains(r#"X-Project: "my-gcp-project""#),
        "{source}"
    );
    let ids: Vec<&str> = w.targets.iter().map(|t| t.resource_id()).collect();
    assert_eq!(ids, ["shop-prod", "shop-api-prod", "shop-export-prod"]);
    assert_eq!(w.service_urls(), ["shop-prod", "shop-api-prod"]);
    assert_eq!(w.invokers, ["group:data-team@example.com"]);
    assert!(
        r.warnings
            .iter()
            .any(|i| i.path == "workflows.nightly.invokers" && i.message.contains("every workflow")),
        "{:#?}",
        r.warnings
    );
    // The schedule starts it.
    assert_eq!(
        r.schedules[0].target,
        ScheduleTarget::Workflow {
            name: "nightly".into(),
            workflow_id: "shop-nightly-prod".into(),
            region: "europe-west1".into(),
            argument: Some(r#"{"full": true}"#.into()),
        }
    );
    assert!(r.first().workflow_region == "europe-west1");
}

#[test]
fn a_stage_overrides_workflow_keys_and_can_drop_one() {
    let (_d, cfg) = load_with_files(WORKFLOWS, &[("workflows/nightly.yaml", NIGHTLY)]);
    let w = &resolve_ok(&cfg, "dev").workflows[0];
    assert_eq!(w.call_log_level, CallLogLevel::AllCalls);
    assert!(
        !w.env.contains_key("STAGE"),
        "null removes an inherited variable"
    );
    assert!(w.env.contains_key("API_URL"));
    let yaml = WORKFLOWS.replace(
        "        env: {STAGE: null}\n",
        "        env: {STAGE: null}\n    schedules: {every-night: null}\n",
    );
    let yaml = yaml.replace(
        "    workflows:\n      nightly:\n        call_log_level",
        "    workflows:\n      nightly: null\n      x:\n        call_log_level",
    );
    let (_d, cfg) = load_with_files(&yaml, &[("workflows/nightly.yaml", NIGHTLY)]);
    let e = resolve_err(&cfg, "dev");
    assert!(
        has_error(&e, "stages.dev.workflows.x.source", "required"),
        "{e:#?}"
    );
}

#[test]
fn an_own_account_is_not_created_unless_asked() {
    let yaml = WORKFLOWS.replace(
        "    description: Nightly export\n",
        "    description: Nightly export\n    service_account: etl-runner@my-gcp-project.iam.gserviceaccount.com\n",
    );
    let (_d, cfg) = load_with_files(&yaml, &[("workflows/nightly.yaml", NIGHTLY)]);
    let w = &resolve_ok(&cfg, "prod").workflows[0];
    assert_eq!(
        w.service_account,
        "etl-runner@my-gcp-project.iam.gserviceaccount.com"
    );
    assert!(!w.identity.create);
    let yaml = yaml.replace(
        "    service_account: etl-runner@",
        "    identity: {create: true, roles: [{role: roles/bigquery.jobUser, project: my-gcp-project}]}\n    service_account: etl-runner@",
    );
    let (_d, cfg) = load_with_files(&yaml, &[("workflows/nightly.yaml", NIGHTLY)]);
    let w = &resolve_ok(&cfg, "prod").workflows[0];
    assert!(w.identity.create);
    assert_eq!(w.identity.roles[0].role, "roles/bigquery.jobUser");
}

#[test]
fn workflow_mistakes_are_reported_with_their_path() {
    let bad_file = "main:\n  steps:\n    - a:\n        return: ${runway.jobs.nope.name}\n";
    let yaml = WORKFLOWS
        .replace(
            "EXPORT_JOB: ${jobs.export.name}",
            "GOOGLE_X: ${jobs.export.bogus}",
        )
        .replace("env: {STAGE: \"${stage}\"}", "source: x.yaml")
        .replace("argument: '{\"full\": true}'", "argument: 'not json'");
    let (_d, cfg) = load_with_files(&yaml, &[("workflows/nightly.yaml", bad_file)]);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "workflows.nightly.source",
            "line 4: `${runway.jobs.nope.name}`: `nope` is not a job"
        ),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "workflows.nightly.env.GOOGLE_X", "reserved"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "workflows.nightly.env.GOOGLE_X", "not `bogus`"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "workflow_defaults.source", "on each workflow"),
        "{e:#?}"
    );
    assert!(
        has_error(&e, "schedules.every-night.argument", "not valid JSON"),
        "{e:#?}"
    );

    let yaml = WORKFLOWS.replace("workflow: nightly", "workflow: other");
    let (_d, cfg) = load_with_files(&yaml, &[]);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "workflows.nightly.source", "cannot read"),
        "{e:#?}"
    );
    assert!(
        has_error(
            &e,
            "schedules.every-night.workflow",
            "`other` is not a workflow"
        ),
        "{e:#?}"
    );
    let yaml = WORKFLOWS.replace("workflow: nightly, argument", "job: export, argument");
    let (_d, cfg) = load_with_files(&yaml, &[("workflows/nightly.yaml", NIGHTLY)]);
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "schedules.every-night.argument",
            "only for a `workflow` target"
        ),
        "{e:#?}"
    );
    let (_d, cfg) = load_with_files(
        WORKFLOWS,
        &[("workflows/nightly.yaml", "main: [unclosed\n")],
    );
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(&e, "workflows.nightly.source", "not valid YAML"),
        "{e:#?}"
    );
}

#[test]
fn repositories_may_be_in_a_multi_region() {
    let yaml = FULL.replace(
        "stages:\n",
        "release:\n  repository:\n    project: my-release-project\n    location: europe\n    repository: docker-releases-eu\n    package: mr-terraform-agent/agent\nstages:\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let r = resolve_ok(&cfg, "prod");
    let rel = r.first().release.repository.clone().unwrap();
    assert_eq!(rel.location, "europe");
    let t = crate::commands::release::Target {
        project: rel.project,
        location: rel.location,
        repository: rel.repository,
        package: rel.package.unwrap(),
    };
    assert_eq!(
        t.image(),
        "europe-docker.pkg.dev/my-release-project/docker-releases-eu/mr-terraform-agent/agent"
    );
    // The build repository too; the build still runs in provider.region.
    let yaml = FULL.replace(
        "  artifact_repository: applications\n",
        "  artifact_repository: applications\n  artifact_location: us\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let d = resolve_ok(&cfg, "prod").first().clone();
    assert!(
        d.build_image()
            .unwrap()
            .starts_with("us-docker.pkg.dev/my-gcp-project/applications/")
    );
    // A misspelt one is still an error, with the valid choices.
    let (_d, cfg) = load_str(&yaml.replace("artifact_location: us", "artifact_location: eu"));
    let e = resolve_err(&cfg, "prod");
    assert!(
        has_error(
            &e,
            "provider.artifact_location",
            "multi-region: `europe`, `us`, `asia`"
        ),
        "{e:#?}"
    );
}

#[test]
fn invokers_resolve_and_a_stage_list_replaces_them() {
    let yaml = FULL
        .replace(
            "  public: false\n",
            "  public: false\n  invokers: [group:ops@example.com, serviceAccount:caller@my-gcp-project.iam.gserviceaccount.com]\n",
        )
        .replace(
            "      max_instances: 2\n",
            "      max_instances: 2\n      invokers: [user:dev@example.com]\n",
        );
    let (_d, cfg) = load_str(&yaml);
    let dev = resolve_ok(&cfg, "dev").deployments[0].clone();
    assert_eq!(dev.service.invokers, ["user:dev@example.com"]);
    let prod = resolve_ok(&cfg, "prod").deployments[0].clone();
    assert_eq!(
        prod.service.invokers,
        [
            "group:ops@example.com",
            "serviceAccount:caller@my-gcp-project.iam.gserviceaccount.com"
        ]
    );
}

#[test]
fn invokers_reject_all_users_and_bad_members() {
    let yaml = FULL.replace(
        "  public: false\n",
        "  public: false\n  invokers: [allUsers, ops@example.com]\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let errors = resolve_err(&cfg, "dev");
    assert!(has_error(&errors, "service.invokers[0]", "public: true"));
    assert!(has_error(&errors, "service.invokers[1]", "IAM principal"));
}

#[test]
fn invokers_warn_when_public_or_listed_twice() {
    let yaml = FULL.replace(
        "  public: false\n",
        "  public: true\n  invokers: [group:ops@example.com, group:OPS@example.com]\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let r = resolve_ok(&cfg, "dev");
    assert_eq!(r.deployments[0].service.invokers, ["group:ops@example.com"]);
    assert!(r.warnings.iter().any(|w| w.path == "service.invokers[1]"));
    assert!(
        r.warnings
            .iter()
            .any(|w| w.path == "service.invokers" && w.message.contains("public"))
    );
}

#[test]
fn stage_service_null_leaves_empty_stage_as_config_error() {
    let yaml = FULL.replace("      max_instances: 2\n", "    service: null\n");
    // Drop the nested `service:` header on dev so `stages.dev.service: null` removes it.
    let yaml = yaml.replace(
        "  dev:\n    service:\n    service: null\n",
        "  dev:\n    service: null\n",
    );
    let (_d, cfg) = load_str(&yaml);
    let errors = resolve_err(&cfg, "dev");
    assert!(
        has_error(&errors, "stages.dev", "has no services or jobs"),
        "{errors:#?}"
    );
}

#[test]
fn nullable_stage_overrides_clear_inherited_settings() {
    let yaml = r#"
version: 1
app: api
provider:
  project: my-gcp-project
  region: europe-west1
  artifact_repository: apps
  source_bucket: src
  build_service_account: builder@my-gcp-project.iam.gserviceaccount.com
vars:
  FOO: bar
  KEEP: yes
service:
  source: .
  dockerfile: Dockerfile
  service_account: runtime@my-gcp-project.iam.gserviceaccount.com
  invokers: [user:ops@example.com]
  vpc:
    network: default
    subnet: default
  custom_audiences: [https://api.example.com]
stages:
  dev:
    vars:
      FOO: null
    service:
      builder: gcr.io/buildpacks/builder:latest
      rebuild: always
      invokers: null
      vpc: null
      custom_audiences: null
"#;
    let (_d, cfg) = load_str(yaml);
    let r = resolve_ok(&cfg, "dev");
    let d = r.first();
    assert!(d.service.invokers.is_empty());
    assert!(d.service.vpc.is_none());
    assert!(d.service.custom_audiences.is_empty());
    match &d.artifact {
        Artifact::Build(b) => {
            assert!(matches!(b.strategy, BuildStrategy::Buildpacks { .. }));
            assert!(b.rebuild_always);
        }
        other => panic!("expected build artifact, got {other:?}"),
    }
}

#[test]
fn file_secret_can_share_name_with_env_and_volume_collision_fails() {
    let yaml = r#"
version: 1
app: api
provider:
  project: my-gcp-project
  region: europe-west1
  artifact_repository: apps
  source_bucket: src
  build_service_account: builder@my-gcp-project.iam.gserviceaccount.com
service:
  image: europe-west1-docker.pkg.dev/my-gcp-project/apps/api:1
  service_account: runtime@my-gcp-project.iam.gserviceaccount.com
  env:
    TLS_CERT: /etc/certs/tls.crt
  secrets:
    TLS_CERT:
      secret: tls-cert
      path: /etc/certs/tls.crt
stages: {dev: {}}
"#;
    let (_d, cfg) = load_str(yaml);
    resolve_ok(&cfg, "dev");

    // Two file secrets whose volume names collide (e.g. `foo-bar` vs `foo_bar`).
    let colliding = yaml.replace(
        "      path: /etc/certs/tls.crt\n",
        "      path: /etc/certs/tls.crt\n    TLS-CERT:\n      secret: tls-cert-2\n      path: /etc/certs2/tls.crt\n",
    );
    let (_d, cfg) = load_str(&colliding);
    let errors = resolve_err(&cfg, "dev");
    assert!(
        has_error(
            &errors,
            "service.secrets.TLS_CERT",
            "collides with `TLS-CERT` on Cloud Run volume name"
        ),
        "{errors:#?}"
    );
}

#[test]
fn workflow_comments_are_ignored_and_unknown_ref_suggests_runway_prefix() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        dir.path().join("etl.yaml"),
        "# comment mentioning ${runway.services.ghost.url}\nmain:\n  steps:\n    - ok:\n        return: ${runway.bogus}\n",
    )
    .unwrap();
    let cfg_path = dir.path().join("runway.yaml");
    std::fs::write(
        &cfg_path,
        r#"
version: 1
app: api
provider:
  project: my-gcp-project
  region: europe-west1
  artifact_repository: apps
  source_bucket: src
  build_service_account: builder@my-gcp-project.iam.gserviceaccount.com
service:
  image: europe-west1-docker.pkg.dev/my-gcp-project/apps/api:1
  service_account: runtime@my-gcp-project.iam.gserviceaccount.com
workflows:
  etl:
    source: etl.yaml
    service_account: wf-runner@my-gcp-project.iam.gserviceaccount.com
stages: {dev: {}}
"#,
    )
    .unwrap();
    let cfg = load(&cfg_path).unwrap();
    let errors = resolve_err(&cfg, "dev");
    assert!(
        !errors.iter().any(|e| e.message.contains("ghost")),
        "commented reference should be ignored: {errors:#?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("${runway.project}")),
        "hint should suggest ${{runway.…}}: {errors:#?}"
    );
}
