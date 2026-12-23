//! Quick Add: list catalog, install/remove versions, switch active version.
//!
//! Installs run in the background; progress arrives as `package-progress`
//! events and the list is refreshed with `packages-changed` when a job ends.
//! A version cannot be removed while it runs or while the settings pin it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_config::AppConfig;
use lumina_config::schema::DatabaseEngine;
use lumina_core::Error;
use lumina_core::types::ServiceKind;
use lumina_packages::{Kind, Progress, Stage};
use lumina_services::install::Install;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_opener::OpenerExt;

use crate::commands::sites;
use crate::error::CommandResult;
use crate::events;
use crate::state::{AppState, Runtime};

/// A running or finished install.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
// Only the TypeScript name changes (JSON never carries a struct's name).
#[serde(rename = "PackageJob")]
pub struct Job {
    pub id: String,
    pub version: String,
    /// `None` while waiting to start.
    pub stage: Option<Stage>,
    pub received: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
    pub done: bool,
    #[serde(skip)]
    cancel: lumina_packages::Cancel,
}

/// Install jobs by `id@version`.
#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, Job>>);

impl Jobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Job>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn key(id: &str, version: &str) -> String {
    format!("{id}@{version}")
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct InstalledVersion {
    pub version: String,
    /// Why it cannot be removed right now, if it cannot.
    pub in_use: Option<String>,
    /// Installed by Quick Add (otherwise unpacked by hand or from Homebrew).
    pub managed: bool,
    pub requires_php: Option<String>,
    /// The Homebrew formula it comes from; Homebrew removes it, not Quick Add.
    pub homebrew: Option<String>,
}

/// How to get a server with Homebrew on macOS and Linux, where its project
/// publishes no download Lumina can install: the standard way there.
#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct HomebrewView {
    /// Whether Homebrew is installed on this computer.
    pub found: bool,
    /// One `brew install …` per version line, newest first.
    pub formulas: Vec<HomebrewFormula>,
}

#[derive(Debug, PartialEq, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct HomebrewFormula {
    /// The version line ("8.4"); `None` for the unversioned formula, which
    /// is Homebrew's newest.
    pub line: Option<String>,
    pub install_command: String,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AvailableVersion {
    pub version: String,
    pub channel: Option<String>,
    pub size: Option<u64>,
    pub requires_php: Option<String>,
    pub installed: bool,
    /// Bytes of an interrupted download that an install resumes.
    pub partial: Option<u64>,
    /// For phpMyAdmin: whether it runs on the active PHP.
    pub compatible: bool,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PackageView {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub description: String,
    pub homepage: String,
    /// The configured choice: "" = newest (phpMyAdmin: newest compatible).
    pub selected: String,
    /// Whether a version can be chosen. Adminer always uses the newest and
    /// Xdebug the build for the active PHP.
    pub pickable: bool,
    /// The version that is used: the running one, else the selected one.
    pub active: Option<String>,
    pub running: Option<String>,
    pub installed: Vec<InstalledVersion>,
    pub available: Vec<AvailableVersion>,
    pub jobs: Vec<Job>,
    /// macOS and Linux: installing it with Homebrew (servers only).
    pub homebrew: Option<HomebrewView>,
}

#[derive(Debug, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PackagesOverview {
    pub packages: Vec<PackageView>,
    /// The PHP version phpMyAdmin is matched against.
    pub php_version: Option<String>,
    /// The phpMyAdmin served at /phpmyadmin/, if any.
    pub db_ui: Option<String>,
    pub catalog_updated: String,
}

/// The config field that selects a version of `id`.
pub(crate) fn selected(cfg: &AppConfig, id: &str) -> Option<String> {
    Some(match id {
        "php" => cfg.php.version.clone(),
        "nginx" => cfg.web.nginx_version.clone(),
        "apache" => cfg.web.apache_version.clone(),
        "mysql" => cfg.database.mysql_version.clone(),
        "mariadb" => cfg.database.mariadb_version.clone(),
        "redis" => cfg.redis.version.clone(),
        "postgresql" => cfg.postgresql.version.clone(),
        "mailpit" => cfg.mailpit.version.clone(),
        "node" => cfg.tools.node.clone(),
        "python" => cfg.tools.python.clone(),
        "composer" => cfg.tools.composer.clone(),
        "phpmyadmin" => cfg.tools.phpmyadmin.clone(),
        "ngrok" => cfg.tools.ngrok.clone(),
        "bun" => cfg.tools.bun.clone(),
        "deno" => cfg.tools.deno.clone(),
        "uv" => cfg.tools.uv.clone(),
        "pnpm" => cfg.tools.pnpm.clone(),
        "cloudflared" => cfg.tools.cloudflared.clone(),
        id if lumina_services::extra::definition(id).is_some() => cfg
            .services
            .get(id)
            .map(|s| s.version.clone())
            .unwrap_or_default(),
        _ => return None,
    })
}

fn set_selected(cfg: &mut AppConfig, id: &str, version: String) -> lumina_core::Result<()> {
    let slot = match id {
        "php" => &mut cfg.php.version,
        "nginx" => &mut cfg.web.nginx_version,
        "apache" => &mut cfg.web.apache_version,
        "mysql" => &mut cfg.database.mysql_version,
        "mariadb" => &mut cfg.database.mariadb_version,
        "redis" => &mut cfg.redis.version,
        "postgresql" => &mut cfg.postgresql.version,
        "mailpit" => &mut cfg.mailpit.version,
        "node" => &mut cfg.tools.node,
        "python" => &mut cfg.tools.python,
        "composer" => &mut cfg.tools.composer,
        "phpmyadmin" => &mut cfg.tools.phpmyadmin,
        "ngrok" => &mut cfg.tools.ngrok,
        "bun" => &mut cfg.tools.bun,
        "deno" => &mut cfg.tools.deno,
        "uv" => &mut cfg.tools.uv,
        "pnpm" => &mut cfg.tools.pnpm,
        "cloudflared" => &mut cfg.tools.cloudflared,
        id if lumina_services::extra::definition(id).is_some() => {
            &mut cfg.services.entry(id.to_owned()).or_default().version
        }
        other => return Err(Error::Other(format!("unknown package `{other}`"))),
    };
    *slot = version;
    Ok(())
}

/// The service a package is, if it is one.
fn service(id: &str) -> Option<ServiceKind> {
    Some(match id {
        "php" => ServiceKind::PhpFcgi,
        "nginx" => ServiceKind::Nginx,
        "apache" => ServiceKind::Apache,
        "mysql" => ServiceKind::Mysql,
        "mariadb" => ServiceKind::Mariadb,
        "redis" => ServiceKind::Redis,
        "postgresql" => ServiceKind::Postgresql,
        "mailpit" => ServiceKind::Mailpit,
        _ => return None,
    })
}

async fn running_version(rt: &Runtime, id: &str) -> Option<String> {
    let stack = &rt.stack;
    match id {
        "php" => stack.php().status().await.runtime.map(|r| r.version),
        "nginx" => stack
            .web_status(ServiceKind::Nginx)
            .await
            .runtime
            .map(|r| r.version),
        "apache" => stack
            .web_status(ServiceKind::Apache)
            .await
            .runtime
            .map(|r| r.version),
        "mysql" => stack
            .database(DatabaseEngine::Mysql)
            .status()
            .await
            .runtime
            .map(|r| r.version),
        "mariadb" => stack
            .database(DatabaseEngine::Mariadb)
            .status()
            .await
            .runtime
            .map(|r| r.version),
        "redis" => stack.redis().status().await.runtime.map(|r| r.version),
        "postgresql" => stack.postgresql().status().await.runtime.map(|r| r.version),
        "mailpit" => stack.mailpit().status().await.runtime.map(|r| r.version),
        _ => None,
    }
}

/// `wanted` among `versions` (newest first): "" = newest, prefix or exact.
pub(crate) fn pick<'a>(versions: &'a [String], wanted: &str) -> Option<&'a String> {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return versions.first();
    }
    versions
        .iter()
        .find(|v| *v == wanted || v.starts_with(&format!("{wanted}.")))
}

async fn view(
    rt: &Runtime,
    jobs: &Jobs,
    package: &lumina_packages::Package,
    cfg: &AppConfig,
    php: Option<&str>,
    db_ui: Option<&str>,
) -> PackageView {
    let pm = &rt.packages;
    let installed = pm.installed(&package.id);
    let formula = homebrew_formula(&package.id);
    // Homebrew versions Lumina uses in place (not already in its own folder).
    let brewed: Vec<Install> = if formula.is_some() {
        service_installs(rt, &package.id)
            .await
            .into_iter()
            .filter(|i| {
                i.homebrew.is_some() && !installed.iter().any(|own| own.version == i.version)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut versions: Vec<String> = installed.iter().map(|i| i.version.clone()).collect();
    versions.extend(brewed.iter().map(|i| i.version.clone()));
    let pickable = selected(cfg, &package.id).is_some();
    let selected = selected(cfg, &package.id).unwrap_or_default();
    let running = running_version(rt, &package.id).await;
    let active = if package.id == "phpmyadmin" {
        db_ui.map(str::to_owned)
    } else {
        running
            .clone()
            .or_else(|| pick(&versions, &selected).cloned())
    };

    let installed_views = installed
        .iter()
        .map(|i| {
            let in_use = if running.as_deref() == Some(i.version.as_str()) {
                Some("running".to_owned())
            } else if !selected.is_empty() && selected == i.version {
                Some("selected".to_owned())
            } else {
                None
            };
            InstalledVersion {
                version: i.version.clone(),
                in_use,
                managed: i.meta.is_some(),
                requires_php: i.meta.as_ref().and_then(|m| m.requires.php.clone()),
                homebrew: None,
            }
        })
        .chain(brewed.iter().map(|i| InstalledVersion {
            version: i.version.clone(),
            in_use: None,
            managed: false,
            requires_php: None,
            homebrew: i.homebrew.clone(),
        }))
        .collect();

    let (os, arch) = lumina_packages::catalog::platform();
    let available = package
        .versions
        .iter()
        .filter(|r| r.fits(os, arch))
        .map(|r| AvailableVersion {
            version: r.version.clone(),
            channel: r.channel.clone(),
            size: r.size,
            requires_php: r.requires.php.clone(),
            installed: versions.contains(&r.version),
            partial: pm.partial_download(&package.id, &r.version),
            compatible: php.is_none_or(|php| {
                lumina_packages::compat::php_satisfies(php, r.requires.php.as_deref())
            }),
        })
        .collect();

    let jobs = jobs
        .lock()
        .values()
        .filter(|j| j.id == package.id)
        .cloned()
        .collect();

    PackageView {
        id: package.id.clone(),
        name: package.name.clone(),
        kind: package.kind,
        description: package.description.clone(),
        homepage: package.homepage.clone(),
        selected,
        pickable,
        active,
        running,
        installed: installed_views,
        available,
        jobs,
        homebrew: formula.map(|formula| HomebrewView {
            found: !lumina_services::install::homebrew_prefixes().is_empty(),
            formulas: homebrew_formulas(formula, homebrew_older(&package.id)),
        }),
    }
}

/// Whether this system can get `id` at all: a catalog download for it, or a
/// Homebrew formula. Valkey and Typesense publish no Windows builds.
pub(crate) fn offered_here(rt: &Runtime, id: &str) -> bool {
    let (os, arch) = lumina_packages::catalog::platform();
    homebrew_formula(id).is_some()
        || rt
            .packages
            .catalog()
            .packages
            .iter()
            .filter(|p| p.id == id)
            .flat_map(|p| &p.versions)
            .any(|r| r.fits(os, arch))
}

/// The Homebrew formula of a server, on macOS and Linux.
fn homebrew_formula(id: &str) -> Option<&'static str> {
    if cfg!(windows) {
        return None;
    }
    Some(match id {
        "php" => "php",
        "nginx" => "nginx",
        "apache" => "httpd",
        "mysql" => "mysql",
        "mariadb" => "mariadb",
        "redis" => "redis",
        "postgresql" => "postgresql@19",
        "mailpit" => "mailpit",
        id => return lumina_services::extra::definition(id).map(|d| d.homebrew),
    })
}

/// Older version lines Homebrew still installs, newest first. PHP 8.0 and 7.4
/// come from the shivammathur/php tap; they install as `php@8.0`, a keg
/// Lumina finds like any other.
fn homebrew_older(id: &str) -> &'static [&'static str] {
    match id {
        "php" => &[
            "php@8.5",
            "php@8.4",
            "php@8.3",
            "php@8.2",
            "php@8.1",
            "shivammathur/php/php@8.0",
            "shivammathur/php/php@7.4",
        ],
        "mariadb" => &[
            "mariadb@12.3",
            "mariadb@11.8",
            "mariadb@11.4",
            "mariadb@10.11",
            "mariadb@10.6",
        ],
        "redis" => &["redis@8.2"],
        "postgresql" => &[
            "postgresql@18",
            "postgresql@17",
            "postgresql@16",
            "postgresql@15",
        ],
        _ => &[],
    }
}

/// The `brew install` commands for `newest` and the `older` lines.
fn homebrew_formulas(newest: &str, older: &[&str]) -> Vec<HomebrewFormula> {
    std::iter::once(newest)
        .chain(older.iter().copied())
        .map(|formula| HomebrewFormula {
            line: formula.rsplit_once('@').map(|(_, line)| line.to_owned()),
            install_command: format!("brew install {formula}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_a_brew_command_per_version_line() {
        let formulas = homebrew_formulas("php", homebrew_older("php"));
        assert_eq!(
            formulas.first(),
            Some(&HomebrewFormula {
                line: None,
                install_command: "brew install php".into()
            })
        );
        assert_eq!(
            formulas.last(),
            Some(&HomebrewFormula {
                line: Some("7.4".into()),
                install_command: "brew install shivammathur/php/php@7.4".into()
            })
        );
        let pg = homebrew_formulas("postgresql@19", homebrew_older("postgresql"));
        let lines: Vec<_> = pg.iter().filter_map(|f| f.line.as_deref()).collect();
        assert_eq!(lines, ["19", "18", "17", "16", "15"]);
        assert_eq!(homebrew_formulas("nginx", homebrew_older("nginx")).len(), 1);
    }
}

/// Every version of a server that Lumina can run, from any source.
async fn service_installs(rt: &Runtime, id: &str) -> Vec<Install> {
    let stack = &rt.stack;
    match id {
        "php" => stack.php().versions().await,
        "nginx" => stack.nginx().versions().await,
        "apache" => stack.apache().versions().await,
        "mysql" => stack.database(DatabaseEngine::Mysql).versions().await,
        "mariadb" => stack.database(DatabaseEngine::Mariadb).versions().await,
        "redis" => stack.redis().versions().await,
        "postgresql" => stack.postgresql().versions().await,
        "mailpit" => stack.mailpit().versions().await,
        id => match lumina_services::extra::definition(id) {
            Some(def) => stack.extras().versions(def).await,
            None => Vec::new(),
        },
    }
}

#[tauri::command]
#[specta::specta]
pub async fn packages_list(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<PackagesOverview> {
    let rt = state.runtime()?;
    let cfg = rt.config();
    let jobs = app.state::<Jobs>();
    let php = rt.stack.php().active_version(&cfg.php).await;
    let db_ui = rt.stack.db_ui(&cfg).await.map(|u| u.version);
    let mut packages = Vec::new();
    for package in &rt.packages.catalog().packages {
        let view = view(&rt, &jobs, package, &cfg, php.as_deref(), db_ui.as_deref()).await;
        // Nothing to install here and nothing installed: leave it out.
        if view.available.is_empty() && view.installed.is_empty() && view.homebrew.is_none() {
            continue;
        }
        packages.push(view);
    }
    Ok(PackagesOverview {
        packages,
        php_version: php,
        db_ui,
        catalog_updated: rt.packages.catalog().updated.clone(),
    })
}

#[derive(Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
struct ProgressEvent {
    id: String,
    version: String,
    stage: Stage,
    received: u64,
    total: Option<u64>,
}

/// Starts installing `id` `version` in the background.
#[tauri::command]
#[specta::specta]
pub fn package_install(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    version: String,
) -> CommandResult<()> {
    let rt = state.runtime()?;
    if rt.packages.catalog().release(&id, &version).is_none() {
        return Err(
            Error::Other(format!("{id} {version} is not available for this system")).into(),
        );
    }
    let jobs = app.state::<Jobs>();
    let job_key = key(&id, &version);
    let cancel = lumina_packages::Cancel::new(AtomicBool::new(false));
    {
        let mut map = jobs.lock();
        if map.get(&job_key).is_some_and(|j| !j.done) {
            return Err(Error::Other(format!("{id} {version} is already being installed")).into());
        }
        map.insert(
            job_key.clone(),
            Job {
                id: id.clone(),
                version: version.clone(),
                stage: None,
                received: 0,
                total: None,
                error: None,
                done: false,
                cancel: cancel.clone(),
            },
        );
    }
    let _ = app.emit(events::PACKAGES_CHANGED, ());

    tauri::async_runtime::spawn(async move {
        let last_emit = Mutex::new(Instant::now() - Duration::from_secs(1));
        let last_stage = Mutex::new(None);
        let progress = |p: Progress| {
            let jobs = app.state::<Jobs>();
            if let Some(job) = jobs.lock().get_mut(&job_key) {
                job.stage = Some(p.stage);
                job.received = p.received;
                job.total = p.total;
            }
            // At most ~8 events a second, plus every stage change.
            let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
            let mut stage = last_stage.lock().unwrap_or_else(|e| e.into_inner());
            if *stage != Some(p.stage) || last.elapsed() > Duration::from_millis(120) {
                *last = Instant::now();
                *stage = Some(p.stage);
                let _ = app.emit(
                    events::PACKAGE_PROGRESS,
                    ProgressEvent {
                        id: id.clone(),
                        version: version.clone(),
                        stage: p.stage,
                        received: p.received,
                        total: p.total,
                    },
                );
            }
        };
        let result = rt.packages.install(&id, &version, &cancel, &progress).await;
        let error = match &result {
            Ok(_) => None,
            Err(lumina_packages::Error::Cancelled) => Some("cancelled".to_owned()),
            Err(e) => Some(e.to_string()),
        };
        let package = rt
            .packages
            .catalog()
            .package(&id)
            .map_or_else(|| id.clone(), |p| p.name.clone());
        match &error {
            None => {
                log::info!("installed {id} {version}");
                crate::notify::send(
                    &app,
                    crate::notify::Note::Installed {
                        package: &package,
                        version: &version,
                    },
                );
            }
            Some(e) => {
                log::warn!("{id} {version} not installed: {e}");
                if !matches!(result, Err(lumina_packages::Error::Cancelled)) {
                    crate::notify::send(
                        &app,
                        crate::notify::Note::InstallFailed {
                            package: &package,
                            version: &version,
                        },
                    );
                }
            }
        }
        {
            let jobs = app.state::<Jobs>();
            let mut map = jobs.lock();
            if error.is_none() {
                map.remove(&job_key);
            } else if let Some(job) = map.get_mut(&job_key) {
                job.done = true;
                job.error = error;
            }
        }
        if result.is_ok() {
            after_change(&app, &rt, &id).await;
        }
        let _ = app.emit(events::PACKAGES_CHANGED, ());
    });
    Ok(())
}

/// Stops an install; the partial download is kept so the next install resumes.
#[tauri::command]
#[specta::specta]
pub fn package_cancel(app: AppHandle, id: String, version: String) {
    if let Some(job) = app.state::<Jobs>().lock().get(&key(&id, &version)) {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

/// Forgets a failed or cancelled job (the "x" on its message).
#[tauri::command]
#[specta::specta]
pub fn package_dismiss(app: AppHandle, id: String, version: String) {
    let jobs = app.state::<Jobs>();
    let mut map = jobs.lock();
    if map.get(&key(&id, &version)).is_some_and(|j| j.done) {
        map.remove(&key(&id, &version));
    }
    drop(map);
    let _ = app.emit(events::PACKAGES_CHANGED, ());
}

/// Deletes a paused download (the "Discard" next to "Resume").
#[tauri::command]
#[specta::specta]
pub fn package_discard(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    version: String,
) -> CommandResult<()> {
    let jobs = app.state::<Jobs>();
    let mut map = jobs.lock();
    if map.get(&key(&id, &version)).is_some_and(|j| !j.done) {
        return Err(Error::Other(format!("{id} {version} is still downloading")).into());
    }
    map.remove(&key(&id, &version));
    drop(map);
    state
        .runtime()?
        .packages
        .discard_partial(&id, &version)
        .map_err(lumina_core::Error::from)?;
    let _ = app.emit(events::PACKAGES_CHANGED, ());
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn package_uninstall(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    version: String,
) -> CommandResult<()> {
    let rt = state.runtime()?;
    let cfg = rt.config();
    if running_version(&rt, &id).await.as_deref() == Some(version.as_str()) {
        return Err(Error::Other(format!("{id} {version} is running; stop it first")).into());
    }
    let profiles = crate::commands::profiles::referencing(&cfg, &id, &version);
    if !profiles.is_empty() {
        return Err(Error::Other(format!(
            "{id} {version} is used by the profile(s) {}; change them first",
            profiles.join(", ")
        ))
        .into());
    }
    if selected(&cfg, &id).is_some_and(|s| s == version) {
        return Err(Error::Other(format!(
            "{id} {version} is selected in the settings; choose another version first"
        ))
        .into());
    }
    rt.packages
        .uninstall(&id, &version)
        .map_err(lumina_core::Error::from)?;
    after_change(&app, &rt, &id).await;
    let _ = app.emit(events::PACKAGES_CHANGED, ());
    Ok(())
}

/// Selects `version` ("" = newest) and applies it: a running service is
/// restarted on the new version.
#[tauri::command]
#[specta::specta]
pub async fn package_set_active(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    version: String,
) -> CommandResult<()> {
    set_active(&app, &state.runtime()?, &id, version).await
}

/// [`package_set_active`], shared with the tray.
pub async fn set_active(
    app: &AppHandle,
    rt: &Arc<Runtime>,
    id: &str,
    version: String,
) -> CommandResult<()> {
    let mut cfg = rt.config();
    set_selected(&mut cfg, id, version)?;
    let warnings = lumina_config::validate::validate(&mut cfg);
    lumina_config::save(&rt.layout.config_file(), &cfg)?;
    *rt.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
    *rt.warnings.write().unwrap_or_else(|e| e.into_inner()) = warnings;
    let _ = app.emit(events::CONFIG_CHANGED, "packages");

    if let Some(kind) = service(id) {
        let running = match kind {
            ServiceKind::Nginx | ServiceKind::Apache => {
                rt.stack.web_status(kind).await.runtime.is_some()
            }
            _ => running_version(rt, id).await.is_some(),
        };
        if running {
            rt.stack.restart(kind, &cfg).await?;
        }
    }
    if let Some(def) = lumina_services::extra::definition(id)
        && rt.stack.extras().is_running(def).await
    {
        rt.stack.restart_extra(id, &cfg).await?;
    }
    after_change(app, rt, id).await;
    let _ = app.emit(events::PACKAGES_CHANGED, ());
    Ok(())
}

/// Follow-up work after a version of `id` appeared, disappeared or was chosen.
async fn after_change(app: &AppHandle, rt: &Arc<Runtime>, id: &str) {
    // Any version change can change what `php`, `node`, `mysql`... run.
    crate::commands::env_path::refresh_shims_later(app);
    if id == "mailpit" && !cfg!(windows) {
        // Outside Windows, PHP's sendmail_path names the Mailpit program.
        crate::commands::settings::restart_php_for_mail(rt).await;
    }
    if id == "phpmyadmin" || id == "php" || id == "adminer" {
        // /phpmyadmin/ and /adminer/ follow the installed versions and the active PHP.
        sites::resync_later(app);
    }
}

/// Opens phpMyAdmin at http(s)://localhost/phpmyadmin/.
#[tauri::command]
#[specta::specta]
pub async fn db_ui_open(app: AppHandle, state: State<'_, AppState>) -> CommandResult<()> {
    open_db_ui(&app, &*state.runtime()?).await
}

/// [`db_ui_open`], shared with the tray.
pub async fn open_db_ui(app: &AppHandle, rt: &Runtime) -> CommandResult<()> {
    let cfg = rt.config();
    if rt.packages.installed("phpmyadmin").is_empty() {
        return Err(Error::not_installed("phpmyadmin", "phpMyAdmin").into());
    }
    if rt.stack.db_ui(&cfg).await.is_none() {
        return Err(Error::Other(
            "no installed phpMyAdmin runs on the active PHP version; install a compatible one in Quick Add".into(),
        )
        .into());
    }
    if rt.stack.running_web().await.is_none() {
        return Err(Error::Other("start the web server first".into()).into());
    }
    let https = cfg.general.auto_ssl && rt.stack.tls_error().is_none();
    let url = match (https, cfg.web.https_port, cfg.web.http_port) {
        (true, 443, _) => "https://localhost/phpmyadmin/".to_owned(),
        (true, port, _) => format!("https://localhost:{port}/phpmyadmin/"),
        (false, _, 80) => "http://localhost/phpmyadmin/".to_owned(),
        (false, _, port) => format!("http://localhost:{port}/phpmyadmin/"),
    };
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| Error::Other(e.to_string()))?;
    Ok(())
}
