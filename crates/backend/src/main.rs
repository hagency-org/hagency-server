#![recursion_limit = "256"]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use hagency_server::MatrixServer;
use hagency_server::browser_auth::BrowserAuth;
use hagency_server::config::Config;
use hagency_server::frontend::Frontend;
use salvo::prelude::*;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Parser)]
#[command(
    version,
    about = "Matrix, OIDC and Hagency administration in one Rust server"
)]
struct Args {
    #[arg(short, long, default_value = "config/dev/hagency.toml")]
    config: PathBuf,
    /// Emit one JSON object per log event. RUST_LOG still controls which events are emitted.
    #[arg(long)]
    json_logs: bool,
    #[arg(long)]
    check_config: bool,
    #[arg(long)]
    list_config_files: bool,
    /// Rename a stopped existing deployment's /_pasion/ identity to /auth/ and exit.
    #[arg(long, conflicts_with_all = ["bootstrap_admin", "check_config", "list_config_files"])]
    migrate_auth_path: bool,
    #[arg(long, requires = "bootstrap_password_file")]
    bootstrap_admin: Option<String>,
    #[arg(long, requires = "bootstrap_admin")]
    bootstrap_password_file: Option<PathBuf>,
    /// Explicitly link the first Pasion administrator to an existing Matrix administrator.
    #[arg(long, requires = "bootstrap_admin")]
    link_existing_matrix_admin: bool,
}
fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()?
        .block_on(run())
}
// An explicit MXID stays authoritative even when its account has not been
// provisioned yet. A failed diagnostic must never change the policy.
async fn check_management_account(pasion: &hagency_server::PasionServer, administrator: &str) {
    use pasion_data::{RepositoryAccess, RepositoryFactory};

    // ManagementPolicy has already validated this as a local MXID.
    let Some((username, _)) = administrator
        .strip_prefix('@')
        .and_then(|id| id.split_once(':'))
    else {
        return;
    };
    let lookup = async {
        let mut repo = pasion.state().repository_factory.create().await?;
        let user = repo.user().find_by_username(username).await?;
        Ok::<_, anyhow::Error>(user.is_some_and(|u| u.username == username))
    };
    match tokio::time::timeout(Duration::from_secs(5), lookup).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => tracing::warn!(
            administrator,
            "configured management administrator has no matching Pasion account"
        ),
        Ok(Err(_)) | Err(_) => tracing::warn!(
            administrator,
            "could not verify the management administrator in Pasion"
        ),
    }
}

async fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.list_config_files {
        println!(
            "{}",
            serde_json::to_string(&Config::config_files(&args.config)?)?
        );
        return Ok(());
    }
    let mut conf = Config::load(&args.config)?;
    anyhow::ensure!(
        conf.pasion.as_ref().is_some_and(|p| p.delegate_matrix_auth),
        "Agent service requires Pasion delegated Matrix authentication"
    );
    if args.check_config {
        println!("Configuration is valid.");
        return Ok(());
    }
    if args.migrate_auth_path {
        let issuer = conf.public_origin.join(hagency_server::pasion::MOUNT)?;
        let changed = hagency_agent_service::store::Store::migrate_auth_path(
            &conf.database_url,
            conf.matrix.server_name.as_str(),
            issuer.as_str(),
        )
        .await?;
        println!(
            "Auth path migration {}.",
            if changed {
                "completed; sign in again"
            } else {
                "already completed"
            }
        );
        return Ok(());
    }
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let log_layer = tracing_subscriber::fmt::layer();
    let log_layer = if args.json_logs {
        log_layer.json().boxed()
    } else {
        log_layer.boxed()
    };
    tracing_subscriber::registry()
        .with(log_layer.with_filter(filter))
        .with(palpo::logging::capture_layer())
        .init();
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("Rustls crypto provider was already initialized"))?;
    conf.prepare_signing_key()?;
    let pasion_config = hagency_server::pasion::prepare(&mut conf).await?;
    let pasion = match &pasion_config {
        Some(figment) => {
            Some(hagency_server::PasionServer::initialize(figment, Default::default()).await?)
        }
        None => None,
    };
    let matrix = MatrixServer::initialize(conf.matrix.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    if let Some(localpart) = &args.bootstrap_admin {
        if conf.pasion.as_ref().is_some_and(|p| p.delegate_matrix_auth) {
            hagency_server::pasion::bootstrap_admin(
                pasion_config.as_ref().unwrap(),
                conf.matrix.server_name.as_str(),
                localpart,
                args.bootstrap_password_file.as_ref().unwrap(),
                args.link_existing_matrix_admin,
            )
            .await?;
        } else {
            anyhow::ensure!(
                !args.link_existing_matrix_admin,
                "linking an existing administrator requires Pasion delegated authentication"
            );
            let user = palpo::core::OwnedUserId::try_from(format!(
                "@{localpart}:{}",
                conf.matrix.server_name
            ))?;
            anyhow::ensure!(user.validate_strict().is_ok(), "invalid bootstrap username");
            anyhow::ensure!(
                !palpo::data::user::user_exists(&user).await?,
                "bootstrap refuses to modify an existing user"
            );
            let password = std::fs::read_to_string(args.bootstrap_password_file.as_ref().unwrap())?;
            let password = password.trim_end_matches(['\r', '\n']);
            anyhow::ensure!(
                password.len() >= 12,
                "bootstrap password must be at least 12 characters"
            );
            palpo::user::create_user(&user, Some(password)).await?;
            palpo::user::make_user_admin(&user).await?;
            tracing::info!(user=%user,"bootstrap administrator created");
        }
    }
    // The new user/device domain uses its own schema and never imports Fleet state.
    let database = conf
        .pasion
        .as_ref()
        .filter(|p| p.delegate_matrix_auth)
        .map(|_| hagency_agent_service::AgentDatabase::connect(&conf.database_url))
        .transpose()?;
    let mut agent_service = if let Some(database) = &database {
        let issuer = conf.public_origin.join("auth/")?;
        let agent_store = hagency_agent_service::store::Store::open_shared(
            database,
            conf.matrix.server_name.as_str(),
            issuer.as_str(),
        )
        .await?;
        let verifier = hagency_agent_service::identity::Verifier::new(
            issuer.clone(),
            conf.internal_origin().join("auth/oauth2/introspect")?,
            conf.internal_origin(),
            conf.matrix
                .admin
                .mas_secret
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing Pasion introspection credential"))?,
            conf.matrix.server_name.to_string(),
        )?
        .with_authorization_window(conf.identity_window_ms()?)?;
        let app = hagency_agent_service::api::App::new(
            agent_store,
            verifier,
            conf.public_origin.clone(),
            issuer,
            conf.matrix.server_name.to_string(),
        );
        // Session creation and renewal introspect through the embedded Pasion.
        Some(match &pasion {
            Some(pasion) => {
                let app = app.with_readiness_check(
                    "pasion",
                    hagency_server::pasion::readiness_check(pasion),
                );
                match pasion.queue_health() {
                    Some(queue) => app.with_pasion_queue_health(move || queue.is_healthy()),
                    None => app,
                }
            }
            None => app,
        })
    } else {
        None
    };
    let mut agent_inbox = if let Some(database) = &database {
        let registration = hagency_server::agent_appservice::prepare(&conf).await?;
        if let Some(app) = agent_service.take() {
            agent_service = Some(app.with_matrix_client(
                hagency_agent_service::matrix_client::MatrixClient::new(
                    conf.internal_origin(),
                    registration.as_token.clone(),
                    conf.matrix.server_name.to_string(),
                )?,
            ));
        }
        Some(
            hagency_agent_service::appservice::Inbox::open_shared(
                database,
                registration.hs_token.clone(),
            )
            .await?
            .with_limits(hagency_agent_service::appservice::Limits {
                max_pending: conf.queue.max_pending as i64,
                max_records: conf.queue.max_records as i64,
                max_bytes: conf.queue.max_bytes as i64,
            })?,
        )
    } else {
        None
    };
    let mut space_kind = None;
    if let (Some(app), Some(database)) = (agent_service.take(), &database) {
        let domain = hagency_agent_service::domain::DomainStore::open_shared(
            database,
            conf.matrix.server_name.as_str(),
            "_hagency_",
        )
        .await?;
        space_kind = Some(hagency_server::space_kind::router(
            domain.clone(),
            conf.public_origin.clone(),
        ));
        let read = hagency_server::matrix_state::shared_reader();
        let gateway = hagency_agent_service::gateway::Gateway::new_shared(
            read,
            format!("@_hagency_service:{}", conf.matrix.server_name),
        )
        .with_joined_rooms(Arc::new(|actor, spaces| {
            Box::pin(hagency_server::matrix_state::joined_project_spaces(
                actor, spaces,
            ))
        }));
        if let Some(inbox) = agent_inbox.take() {
            let known_domain = domain.clone();
            let service_mxid = format!("@_hagency_service:{}", conf.matrix.server_name);
            agent_inbox = Some(inbox.with_known_user(Arc::new(move |mxid| {
                let domain = known_domain.clone();
                let service = service_mxid.clone();
                Box::pin(async move {
                    if mxid == service {
                        Ok(true)
                    } else {
                        domain.known_puppet(&mxid).await
                    }
                })
            })));
        }
        let transport = hagency_agent_service::transport::TransportStore::open_shared(
            database,
            hagency_agent_service::transport::Limits {
                event_ttl_ms: conf.queue.event_ttl_ms,
                worker_lease_ms: conf.queue.lease_ms,
                ..Default::default()
            },
        )
        .await?;
        let mut app = app
            .with_domain(domain, gateway)
            .with_transport(transport)
            .with_project_board_enabled(conf.project_board_enabled);
        let management = &conf.management;
        if management.enabled.unwrap_or(true) {
            let pasion = pasion
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("agent service requires Pasion"))?;
            let policy = match &management.administrator {
                Some(administrator) => {
                    let policy = hagency_agent_service::management_types::ManagementPolicy::new(
                        administrator.clone(),
                        conf.matrix.server_name.as_str(),
                    )?;
                    check_management_account(pasion, administrator).await;
                    policy
                }
                None => {
                    if let Some(username) = &args.bootstrap_admin {
                        tracing::info!(
                            username,
                            "bootstrap account has Hagency management access through its Pasion administrator role"
                        );
                    }
                    hagency_server::pasion::management_policy(
                        pasion,
                        conf.matrix.server_name.to_string(),
                    )
                }
            };
            app = app.with_management(
                policy
                    .with_project_reservations(
                        management.enable_project_reservations.unwrap_or(false),
                    )
                    .with_parent_settlement(management.enable_parent_settlement)
                    .with_project_setup(management.enable_project_setup)
                    .with_agent_admission(management.enable_agent_admission.unwrap_or(false))
                    .with_agent_executor(management.enable_agent_executor)
                    .with_agent_matrix_provisioning(management.enable_agent_matrix_provisioning)
                    .with_agent_runtime_provisioning(management.enable_agent_runtime_provisioning)
                    .with_shared_execution(management.enable_shared_execution)
                    .with_require_isolated_executor(management.require_isolated_executor)
                    .with_shared_successors(management.enable_shared_successors)
                    .with_shared_durable_intake(management.enable_shared_durable_intake)
                    .with_shared_demands(management.enable_shared_demands)
                    .with_shared_thread_context(management.enable_shared_thread_context)
                    .with_agent_budget_deltas(management.enable_agent_budget_deltas)
                    .with_shared_budget_execution(management.enable_shared_budget_execution)
                    .with_pool_grant_succession(management.enable_pool_grant_succession)
                    .with_shared_demand_reoffers(management.enable_shared_demand_reoffers),
            );
        }
        if let Some(gitfab) = &conf.gitfab
            && let Some(journal) = &gitfab.journal_file
        {
            let signer = hagency_server::gitfab::Signer::load(gitfab)?;
            if let Some(dir) = journal.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let recorder = hagency_agent_service::orchestrator::Recorder::open(
                journal,
                signer.shared_key(),
                signer.public_key_ref(),
            )
            .map_err(|e| anyhow::anyhow!("gitfab.journal_file: {e}"))?;
            tracing::info!(journal = %journal.display(), "GitFab orchestrator enabled");
            app = app.with_gitfab_orchestrator(
                recorder,
                gitfab.stage_timeout_minutes.map(|m| i64::from(m) * 60_000),
            );
            if gitfab.github_token_file.is_some() || gitfab.gitcode_token_file.is_some() {
                let hosts = hagency_agent_service::orchestrator_git::GitHosts::load(
                    gitfab
                        .github_token_file
                        .as_deref()
                        .map(|f| (f, gitfab.github_api.as_deref())),
                    gitfab
                        .gitcode_token_file
                        .as_deref()
                        .map(|f| (f, gitfab.gitcode_api.as_deref())),
                )
                .map_err(|e| anyhow::anyhow!("gitfab token file {e}"))?
                .with_projects(
                    gitfab
                        .repos
                        .iter()
                        .map(|(p, r)| (p.as_str(), r.backend.as_str(), r.repo.as_str())),
                )
                .map_err(|e| anyhow::anyhow!("gitfab.repos.{e}"))?;
                if gitfab.repos.is_empty() {
                    tracing::warn!(
                        "no [gitfab.repos] binding: every GitFab run will be refused until a project is bound to its repository"
                    );
                }
                tracing::info!(
                    github = hosts.github.is_some(),
                    gitcode = hosts.gitcode.is_some(),
                    projects = hosts.projects.len(),
                    "GitFab Pull Requests and Releases enabled"
                );
                app = app.with_gitfab_git(hosts);
            }
            if let Some(file) = &gitfab.board_token_file {
                let token = hagency_agent_service::orchestrator_git::read_token(file)
                    .map_err(|e| anyhow::anyhow!("gitfab.board_token_file {e}"))?;
                app = app.with_gitfab_board_token(token);
                tracing::info!("GitFab board Agent status enabled");
            }
            if let Some(team) = &gitfab.team {
                let team = hagency_agent_service::orchestrator_team::Team::new(
                    team.iter()
                        .map(|(role, r)| (role.as_str(), r.capabilities.clone())),
                )
                .map_err(|e| anyhow::anyhow!("gitfab.team: {e}"))?;
                tracing::info!("GitFab fixed Agent team declared");
                app = app.with_gitfab_team(team);
            }
        }
        agent_service = Some(app);
    }
    let browser_auth = BrowserAuth::new(&conf).await?;
    let mut matrix_router = Router::new();
    if conf.pasion.as_ref().is_some_and(|p| p.delegate_matrix_auth) {
        matrix_router =
            matrix_router.hoop(hagency_server::pasion::DelegatedAdminGuard::new(&conf)?);
    }
    matrix_router = matrix_router.push(matrix.router());
    let mut router = Router::new();
    // The agent service below handles all other /hagency/api/v1 paths.
    if let Some(kind) = space_kind {
        router = router.push(kind);
    }
    if let Some(service) = &agent_service {
        router = router.push(service.router());
        if let Some(board) = service.gitfab_board_router() {
            router = router.push(board);
        }
    }
    if let Some(inbox) = &agent_inbox {
        router = router.push(inbox.router());
    }
    if let Some(app) = &agent_service {
        router = router
            .push(app.readiness_router())
            .push(app.worker_health_router());
    }
    if let Some(gitfab) = &conf.gitfab {
        let signer = hagency_server::gitfab::Signer::load(gitfab)?;
        tracing::info!(key_id = %signer.key().id, "GitFab event signing key loaded");
        router = router.push(signer.router());
    }
    let frontend = Frontend::new(&conf);
    frontend.preserve_assets().await?;
    let mut router = router
        .push(browser_auth.router())
        .push(Router::with_path("hagency/api/{**path}").goal(unknown_hagency_api))
        .push(Router::with_path("api/{**path}").goal(unknown_hagency_api))
        .push(matrix_router)
        .push(Router::with_path("healthz").get(health))
        .push(frontend.router());
    if let Some(pasion) = &pasion {
        router = Router::new()
            .push(
                pasion
                    .router(
                        &conf.pasion.as_ref().unwrap().resources()?,
                        Some(hagency_server::pasion::MOUNT),
                    )
                    .hoop(hagency_server::pasion::TransportPeer::from_config(&conf)?),
            )
            .push(router);
    }
    // The outer middleware merges Vary after embedded CORS completes.
    let service = matrix
        .configure_service(Service::new(router).hoop(hagency_server::frontend::frontend_vary));
    let identity_worker = agent_service
        .as_ref()
        .zip(agent_inbox.as_ref())
        .and_then(|(app, inbox)| app.start_matrix_readiness(inbox.clone()));
    let delivery_worker = agent_service
        .as_ref()
        .zip(agent_inbox.as_ref())
        .and_then(|(app, inbox)| app.start_delivery(inbox.clone()));
    let cleanup_worker = agent_service.as_ref().and_then(|app| app.start_cleanup());
    let orchestrator_worker = agent_service
        .as_ref()
        .and_then(|app| app.start_orchestrator());
    let acceptor = TcpListener::new(conf.listen).try_bind().await?;
    let server = Server::new(acceptor);
    let handle = server.handle();
    let runtime = agent_service.as_ref().map(|app| app.worker_runtime());
    let mut workers = delivery_worker
        .into_iter()
        .chain(cleanup_worker)
        .chain(orchestrator_worker)
        .collect::<Vec<_>>();
    tracing::info!(listen=%conf.listen,public_origin=%conf.public_origin,"hagency-server started");
    let serving = server.serve(service);
    tokio::pin!(serving);
    tokio::select! {
        _=&mut serving=>{
            if let Some(runtime)=&runtime {
                hagency_agent_service::worker_runtime::drain_workers(runtime,&mut workers,Duration::from_secs(2)).await;
            }
        },
        _=shutdown_signal()=>{
            if let Some(runtime)=&runtime {runtime.begin_shutdown();}
            // Keep serving internal Matrix upload/send calls while already claimed
            // work records its actual outcome. No queue may claim another item.
            let shutdown=async {
                if let Some(runtime)=&runtime {
                    hagency_agent_service::worker_runtime::drain_workers(runtime,&mut workers,Duration::from_secs(35)).await;
                }
                handle.stop_graceful(Some(Duration::from_secs(15)));
            };
            tokio::join!(shutdown,&mut serving);
        }
    }
    if let Some(worker) = identity_worker {
        worker.abort();
        let _ = worker.await;
    }
    if let Some(pasion) = pasion {
        tokio::time::timeout(Duration::from_secs(15), pasion.shutdown())
            .await
            .map_err(|_| anyhow::anyhow!("Pasion workers did not stop within 15 seconds"))?;
    }
    Ok(())
}
#[handler]
async fn health() -> &'static str {
    "ok"
}
#[handler]
async fn unknown_hagency_api(res: &mut Response) {
    res.status_code(StatusCode::NOT_FOUND);
    res.render(Json(serde_json::json!({"code":"not_found"})));
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {_=ctrl_c=>(),_=terminate.recv()=>()}
    }
    #[cfg(not(unix))]
    ctrl_c.await.expect("shutdown signal");
}
