//! End-to-end CLI orchestration over replaceable discovery, search, selection, and download services.

use crate::browser::{BrowserSession, NavigationPolicy};
use crate::cli::Cli;
use crate::config::{AppConfig, ConfigEnvironment, ConfigPaths, DiscoveryConfig, load_or_create};
use crate::discovery::{DiscoveryEngine, DiscoveryError, DiscoveryReport};
use crate::downloader::LocalDownloader;
use crate::model::{MagnetUri, TorrentResult};
use crate::search::{SearchEngine, SearchError, SearchFailure};
use crate::selection::{ResultChooser, TerminalChooser, format_result};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use console::style;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant as TokioInstant;

const MAX_QUERY_CHARACTERS: usize = 512;
const MAX_QUERY_BYTES: usize = 2_048;

#[async_trait]
pub trait WorkflowProvider: Send {
    async fn collect(&mut self, query: &str) -> Result<Vec<TorrentResult>>;
}

#[async_trait]
pub trait DownloadService: Send {
    async fn download(&mut self, magnet: &MagnetUri, output_directory: &Path) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub selected: TorrentResult,
    pub downloaded: bool,
}

pub async fn run(cli: Cli) -> Result<()> {
    run_with_policy(cli, NavigationPolicy::production()).await
}

async fn run_with_policy(cli: Cli, policy: NavigationPolicy) -> Result<()> {
    let environment = ConfigEnvironment::current();
    let paths = ConfigPaths::resolve(cli.config.as_deref(), &environment)?;
    let mut loaded = load_or_create(paths)?;
    loaded.config.apply_cli(&cli)?;
    if loaded.created {
        eprintln!(
            "{} {}",
            style("Created configuration:").bold(),
            loaded.paths.config_file.display()
        );
    }

    let workflow_deadline =
        TokioInstant::now() + Duration::from_secs(loaded.config.browser.overall_timeout_seconds);
    eprintln!("{}", style("Starting isolated Chromium...").bold());
    let mut browser = BrowserSession::launch(&loaded.config.browser, policy)
        .await
        .context("browser stage failed")?;
    let result_timeout = Duration::from_secs(loaded.config.browser.selector_timeout_seconds);
    let mut provider = BrowserWorkflowProvider {
        browser: &mut browser,
        discovery_engine: DiscoveryEngine::with_policy(&loaded.paths.cache_dir, policy),
        discovery_settings: loaded.config.discovery.clone(),
        search_engine: SearchEngine::new(result_timeout),
        diagnostics: Vec::new(),
    };

    eprintln!("{}", style("Discovering rendered proxy pages...").bold());
    let remaining = workflow_deadline.saturating_duration_since(TokioInstant::now());
    let results = if remaining.is_zero() {
        Err(anyhow!("browser workflow exceeded its overall time budget"))
    } else {
        tokio::time::timeout(remaining, collect_results(&mut provider, &cli.query))
            .await
            .unwrap_or_else(|_| Err(anyhow!("browser workflow exceeded its overall time budget")))
    };
    let diagnostics = std::mem::take(&mut provider.diagnostics);
    drop(provider);
    let shutdown = browser.shutdown().await;
    let results = results?;
    shutdown.context("browser shutdown failed")?;
    for diagnostic in diagnostics {
        eprintln!("{diagnostic}");
    }

    let mut chooser = TerminalChooser::new(loaded.config.search.max_title_characters.get());
    let mut downloader = ProductionDownloader(LocalDownloader::from_current_path(
        loaded.config.downloader.client,
    ));
    let outcome =
        complete_results(results, &loaded.config, &cli, &mut chooser, &mut downloader).await?;
    if outcome.downloaded {
        println!("{}", style("Download completed.").bold().green());
    }
    Ok(())
}

pub async fn collect_results(
    provider: &mut dyn WorkflowProvider,
    query: &str,
) -> Result<Vec<TorrentResult>> {
    validate_query(query)?;
    provider.collect(query).await
}

fn validate_query(query: &str) -> Result<()> {
    if query.trim().is_empty() {
        bail!("search query cannot be empty");
    }
    if query.len() > MAX_QUERY_BYTES || query.chars().count() > MAX_QUERY_CHARACTERS {
        bail!(
            "search query exceeds the limit of {MAX_QUERY_CHARACTERS} characters or {MAX_QUERY_BYTES} UTF-8 bytes"
        );
    }
    Ok(())
}

pub async fn complete_results(
    results: Vec<TorrentResult>,
    config: &AppConfig,
    cli: &Cli,
    chooser: &mut dyn ResultChooser,
    downloader: &mut dyn DownloadService,
) -> Result<RunOutcome> {
    if results.is_empty() {
        bail!("no torrent results were found for the supplied query");
    }
    let limited: Vec<_> = results
        .into_iter()
        .take(config.search.result_limit.get())
        .collect();
    if limited.is_empty() {
        bail!("no eligible torrent results remain after applying the result limit");
    }
    let selected_index = chooser.choose(&limited, cli.auto)?;
    let selected = limited
        .get(selected_index)
        .cloned()
        .ok_or_else(|| anyhow!("selection returned an out-of-range result index"))?;
    println!(
        "{} {}",
        style(if cli.dry_run {
            "Selected (dry run):"
        } else {
            "Selected:"
        })
        .bold()
        .green(),
        format_result(&selected, config.search.max_title_characters.get())
    );

    if cli.dry_run {
        return Ok(RunOutcome {
            selected,
            downloaded: false,
        });
    }
    downloader
        .download(&selected.magnet, &config.downloader.output_directory)
        .await?;
    Ok(RunOutcome {
        selected,
        downloaded: true,
    })
}

struct BrowserWorkflowProvider<'a> {
    browser: &'a mut BrowserSession,
    discovery_engine: DiscoveryEngine,
    discovery_settings: DiscoveryConfig,
    search_engine: SearchEngine,
    diagnostics: Vec<String>,
}

#[async_trait]
impl WorkflowProvider for BrowserWorkflowProvider<'_> {
    async fn collect(&mut self, query: &str) -> Result<Vec<TorrentResult>> {
        let mut run = self
            .discovery_engine
            .start_discovery_run(&self.discovery_settings);
        let mut search_failures = Vec::new();
        let mut validated_any = false;
        let mut announced_search = false;
        let found = loop {
            let Some(validated) = self
                .discovery_engine
                .validate_next_candidate(self.browser, &mut run)
                .await
            else {
                break None;
            };
            validated_any = true;
            if !announced_search {
                eprintln!("{}", style("Searching rendered candidate pages...").bold());
                announced_search = true;
            }
            match self
                .search_engine
                .search_candidates(self.browser, &[validated], query)
                .await
            {
                Ok(outcome) => {
                    search_failures.extend(outcome.failures);
                    break Some(outcome.results);
                }
                Err(error) => search_failures.extend(error.failures),
            }
        };
        let report = self.discovery_engine.finish_discovery_run(run);
        if let Some(results) = found {
            record_workflow_diagnostics(self, &report, &search_failures);
            return Ok(results);
        }
        if !validated_any {
            return Err(discovery_error(DiscoveryError::NoUsableCandidates {
                failures: report.failures,
                cache_warning: report.cache_warning,
            }));
        }
        Err(search_error(SearchError {
            failures: search_failures,
        }))
    }
}

fn record_workflow_diagnostics(
    provider: &mut BrowserWorkflowProvider<'_>,
    report: &DiscoveryReport,
    search_failures: &[SearchFailure],
) {
    if !report.failures.is_empty() {
        provider.diagnostics.push(format!(
            "Discovery skipped {} source/candidate attempt(s): {}",
            report.failures.len(),
            report
                .failures
                .iter()
                .take(3)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if let Some(warning) = &report.cache_warning {
        provider
            .diagnostics
            .push(format!("Cache warning: {warning}"));
    }
    if !search_failures.is_empty() {
        provider.diagnostics.push(format!(
            "Search skipped {} candidate(s): {}",
            search_failures.len(),
            search_failures
                .iter()
                .take(3)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
}

fn discovery_error(error: DiscoveryError) -> anyhow::Error {
    let summary = error
        .failures()
        .iter()
        .take(5)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    if summary.is_empty() {
        anyhow!(error)
    } else {
        anyhow!("{error}: {summary}")
    }
}

fn search_error(error: SearchError) -> anyhow::Error {
    let summary = error
        .failures
        .iter()
        .take(5)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    if summary.is_empty() {
        anyhow!(error)
    } else {
        anyhow!("{error}: {summary}")
    }
}

struct ProductionDownloader(LocalDownloader);

#[async_trait]
impl DownloadService for ProductionDownloader {
    async fn download(&mut self, magnet: &MagnetUri, output_directory: &Path) -> Result<()> {
        crate::downloader::ensure_aria2_dht_files();
        let outcome = self.0.download(magnet, output_directory).await?;
        if outcome.new_files.is_empty() {
            println!("Downloader completed; no newly created files could be attributed.");
        } else {
            println!("Downloaded files:");
            for file in outcome.new_files {
                let path =
                    crate::model::sanitize_display_text(&file.relative_path.to_string_lossy(), 512);
                println!(
                    "  {} ({})",
                    path,
                    crate::selection::human_size(Some(file.size_bytes))
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{FormMethod, QueryInput, ValidatedCandidate, normalize_candidate};
    use crate::model::MagnetUri;
    use clap::Parser;
    use std::fs;
    use std::io;
    use std::num::NonZeroUsize;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    fn torrent(name: &str, hash: &str, seeders: u64) -> TorrentResult {
        TorrentResult {
            name: name.to_string(),
            magnet: MagnetUri::from_str(&format!("magnet:?xt=urn:btih:{hash}&dn={name}"))
                .expect("magnet"),
            seeders: Some(seeders),
            leechers: Some(1),
            size_bytes: Some(1024),
            category: Some("Legal".to_string()),
            source_host: "proxy.example".to_string(),
        }
    }

    fn candidate() -> ValidatedCandidate {
        let url = url::Url::parse("https://93.184.216.30/").expect("candidate URL");
        ValidatedCandidate {
            candidate: normalize_candidate(url.clone()).expect("candidate"),
            rendered_url: url.clone(),
            search_form: crate::discovery::SearchForm {
                form_index: 0,
                input: QueryInput {
                    input_index: 0,
                    name: Some("q".to_string()),
                    id: None,
                },
                action: url,
                method: FormMethod::Get,
                controls: Vec::new(),
            },
        }
    }

    struct MockProvider {
        candidates: Vec<ValidatedCandidate>,
        results: Vec<TorrentResult>,
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl WorkflowProvider for MockProvider {
        async fn collect(&mut self, _query: &str) -> Result<Vec<TorrentResult>> {
            self.calls.lock().expect("call lock").push("discover");
            if self.candidates.is_empty() {
                bail!("discovery returned no validated candidates");
            }
            self.calls.lock().expect("call lock").push("search");
            Ok(self.results.clone())
        }
    }

    #[tokio::test]
    async fn orchestration_calls_mock_discovery_before_mock_search() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let expected = torrent("top", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 50);
        let mut provider = MockProvider {
            candidates: vec![candidate()],
            results: vec![expected.clone()],
            calls: Arc::clone(&calls),
        };

        let results = collect_results(&mut provider, "query")
            .await
            .expect("collect results");

        assert_eq!(results, vec![expected]);
        assert_eq!(
            calls.lock().expect("call lock").as_slice(),
            ["discover", "search"]
        );
    }

    #[tokio::test]
    async fn invalid_queries_fail_before_discovery_without_echoing_input() {
        for query in ["   ".to_string(), "secret".repeat(400)] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let mut provider = MockProvider {
                candidates: vec![candidate()],
                results: Vec::new(),
                calls: Arc::clone(&calls),
            };

            let error = collect_results(&mut provider, &query)
                .await
                .expect_err("invalid query must fail");

            assert!(calls.lock().expect("call lock").is_empty());
            assert!(!error.to_string().contains(&query));
        }
    }

    struct FixedChooser(usize);

    impl ResultChooser for FixedChooser {
        fn choose(&mut self, _results: &[TorrentResult], automatic: bool) -> Result<usize> {
            assert!(automatic);
            Ok(self.0)
        }
    }

    struct RecordingDownloader {
        calls: usize,
        output: Option<PathBuf>,
    }

    #[async_trait]
    impl DownloadService for RecordingDownloader {
        async fn download(&mut self, _magnet: &MagnetUri, output_directory: &Path) -> Result<()> {
            self.calls += 1;
            self.output = Some(output_directory.to_path_buf());
            Ok(())
        }
    }

    #[tokio::test]
    async fn dry_run_applies_limit_selects_top_and_never_downloads() {
        let cli = Cli::try_parse_from(["pbtdl", "query", "--auto", "--dry-run", "--results", "1"])
            .expect("CLI");
        let mut config = AppConfig::default();
        config.apply_cli(&cli).expect("valid CLI overrides");
        let top = torrent("top", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 100);
        let lower = torrent("lower", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", 10);
        let mut chooser = FixedChooser(0);
        let mut downloader = RecordingDownloader {
            calls: 0,
            output: None,
        };

        let outcome = complete_results(
            vec![top.clone(), lower],
            &config,
            &cli,
            &mut chooser,
            &mut downloader,
        )
        .await
        .expect("dry run");

        assert_eq!(outcome.selected, top);
        assert!(!outcome.downloaded);
        assert_eq!(downloader.calls, 0);
    }

    #[tokio::test]
    async fn empty_results_return_clear_error() {
        let cli = Cli::try_parse_from(["pbtdl", "query", "--auto", "--dry-run"]).expect("CLI");
        let mut chooser = FixedChooser(0);
        let mut downloader = RecordingDownloader {
            calls: 0,
            output: None,
        };

        let error = complete_results(
            Vec::new(),
            &AppConfig::default(),
            &cli,
            &mut chooser,
            &mut downloader,
        )
        .await
        .expect_err("empty results must fail");

        assert!(error.to_string().contains("no torrent results"));
        assert_eq!(downloader.calls, 0);
    }

    async fn serve(
        body_for_path: Arc<dyn Fn(&str) -> String + Send + Sync>,
    ) -> (url::Url, JoinHandle<io::Result<()>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind local server");
        let address = listener.local_addr().expect("server address");
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await?;
                let body_for_path = Arc::clone(&body_for_path);
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 8192];
                    let count = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..count]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = body_for_path(path);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (
            url::Url::parse(&format!("http://{address}/")).expect("local URL"),
            task,
        )
    }

    fn write_fake_downloader(directory: &Path, marker: &Path) {
        let executable = directory.join("aria2c");
        let script = format!(
            r#"#!/bin/sh
set -eu
printf 'invoked' > '{}'
output=''
while [ "$#" -gt 0 ]; do
  if [ "$1" = '--dir' ]; then output="$2"; shift 2; else shift; fi
done
printf 'local fixture' > "$output/legal-fixture.bin"
"#,
            marker.display()
        );
        fs::write(&executable, script).expect("write fake downloader");
        let mut permissions = fs::metadata(&executable)
            .expect("fake downloader metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).expect("make fake downloader executable");
    }

    #[tokio::test]
    #[ignore = "requires a system Chrome/Chromium executable"]
    async fn complete_local_workflow_uses_fallback_and_fake_downloader() {
        if crate::browser::locate_browser(None).is_err() {
            eprintln!("skipping: no system Chrome or Chromium executable");
            return;
        }

        let (blocked_url, blocked_server) = serve(Arc::new(|_| {
            include_str!("../tests/fixtures/discovery/blocked.html").to_string()
        }))
        .await;
        let (malformed_url, malformed_server) = serve(Arc::new(|_| {
            include_str!("../tests/fixtures/discovery/deceptive.html").to_string()
        }))
        .await;
        let working_handler: Arc<dyn Fn(&str) -> String + Send + Sync> = Arc::new(|path| {
            if path.starts_with("/search?") {
                include_str!("../tests/fixtures/search/classic.html").to_string()
            } else {
                include_str!("../tests/fixtures/discovery/valid_candidate.html").to_string()
            }
        });
        let (working_url, working_server) = serve(working_handler).await;
        let source_body = format!(
            "<!doctype html><a href=\"{blocked_url}\">TPB proxy blocked</a><a href=\"{malformed_url}\">TPB proxy malformed</a><a href=\"{working_url}\">TPB proxy working</a>"
        );
        let (source_url, source_server) = serve(Arc::new(move |_| source_body.clone())).await;

        let temp = tempfile::tempdir().expect("temporary workflow directory");
        let paths = ConfigPaths {
            config_file: temp.path().join("xdg/config/pbtdl/pbtdl.toml"),
            cache_dir: temp.path().join("xdg/cache/pbtdl"),
        };
        let mut loaded = load_or_create(paths.clone()).expect("create default configuration");
        assert!(loaded.created);
        assert_eq!(loaded.paths, paths);
        assert_eq!(
            fs::read_to_string(&loaded.paths.config_file).expect("read generated configuration"),
            crate::config::DEFAULT_CONFIG_TEMPLATE
        );
        loaded.config.discovery.source_pages = vec![source_url];
        loaded.config.discovery.seed_candidates.clear();
        loaded.config.discovery.max_source_pages = NonZeroUsize::new(1).expect("nonzero");
        loaded.config.discovery.max_candidates = NonZeroUsize::new(8).expect("nonzero");
        loaded.config.browser.navigation_timeout_seconds = 10;
        loaded.config.browser.selector_timeout_seconds = 10;
        loaded.config.browser.overall_timeout_seconds = 45;

        let policy = NavigationPolicy::local_test_pages();
        let mut browser = BrowserSession::launch(&loaded.config.browser, policy)
            .await
            .expect("launch isolated browser");
        let profile = browser.profile_path().expect("owned profile").to_path_buf();
        let mut provider = BrowserWorkflowProvider {
            browser: &mut browser,
            discovery_engine: DiscoveryEngine::with_policy(&loaded.paths.cache_dir, policy),
            discovery_settings: loaded.config.discovery.clone(),
            search_engine: SearchEngine::new(Duration::from_secs(10)),
            diagnostics: Vec::new(),
        };

        let results = collect_results(&mut provider, "legal test image")
            .await
            .expect("discover fallback and search rendered results");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "Ubuntu 🐧 résumé");
        assert!(
            provider
                .diagnostics
                .iter()
                .any(|message| message.contains("skipped 2"))
        );
        drop(provider);
        browser.shutdown().await.expect("shutdown browser");
        assert!(!profile.exists());

        let fake_bin = temp.path().join("fake-bin");
        let output = temp.path().join("downloads");
        let marker = temp.path().join("fake-client-invoked");
        fs::create_dir(&fake_bin).expect("create fake binary directory");
        write_fake_downloader(&fake_bin, &marker);
        let local_downloader = || {
            ProductionDownloader(LocalDownloader::with_path_entries(
                crate::config::DownloaderPreference::Aria2c,
                vec![fake_bin.clone()],
            ))
        };
        let output_text = output.to_str().expect("UTF-8 output path");
        let dry_cli = Cli::try_parse_from([
            "pbtdl",
            "legal test image",
            "--auto",
            "--dry-run",
            "--output",
            output_text,
        ])
        .expect("dry-run CLI");
        loaded
            .config
            .apply_cli(&dry_cli)
            .expect("apply dry-run CLI");
        let mut dry_chooser = TerminalChooser::new(80);
        let mut dry_downloader = local_downloader();
        let dry_outcome = complete_results(
            results.clone(),
            &loaded.config,
            &dry_cli,
            &mut dry_chooser,
            &mut dry_downloader,
        )
        .await
        .expect("complete dry run");
        assert!(!dry_outcome.downloaded);
        assert!(!marker.exists());

        let download_cli = Cli::try_parse_from([
            "pbtdl",
            "legal test image",
            "--auto",
            "--output",
            output_text,
        ])
        .expect("download CLI");
        loaded
            .config
            .apply_cli(&download_cli)
            .expect("apply download CLI");
        let mut chooser = TerminalChooser::new(80);
        let mut downloader = local_downloader();
        let outcome = complete_results(
            results,
            &loaded.config,
            &download_cli,
            &mut chooser,
            &mut downloader,
        )
        .await
        .expect("invoke fake downloader");
        assert!(outcome.downloaded);
        assert!(marker.exists());
        assert_eq!(
            fs::read(output.join("legal-fixture.bin")).expect("fake downloaded file"),
            b"local fixture"
        );

        source_server.abort();
        blocked_server.abort();
        malformed_server.abort();
        working_server.abort();
    }

    #[tokio::test]
    #[ignore = "requires a system Chrome/Chromium executable"]
    async fn local_fixture_cli_dry_run_completes_without_downloader() {
        if crate::browser::locate_browser(None).is_err() {
            eprintln!("skipping: no system Chrome or Chromium executable");
            return;
        }
        let candidate_handler: Arc<dyn Fn(&str) -> String + Send + Sync> = Arc::new(|path| {
            if path.starts_with("/search?") {
                include_str!("../tests/fixtures/search/classic.html").to_string()
            } else {
                include_str!("../tests/fixtures/discovery/valid_candidate.html").to_string()
            }
        });
        let (candidate_url, candidate_server) = serve(candidate_handler).await;
        let source_body =
            format!("<!doctype html><a href=\"{candidate_url}\">TPB proxy local fixture</a>");
        let source_handler: Arc<dyn Fn(&str) -> String + Send + Sync> =
            Arc::new(move |_| source_body.clone());
        let (source_url, source_server) = serve(source_handler).await;
        let temp = tempfile::tempdir().expect("temporary directory");
        let config_path = temp.path().join("pbtdl.toml");
        let config = format!(
            r#"schema_version = 1
[discovery]
source_pages = ["{source_url}"]
seed_candidates = []
max_source_pages = 1
max_candidates = 4
cache_ttl_seconds = 60

[browser]
headless = true
navigation_timeout_seconds = 10
selector_timeout_seconds = 10
overall_timeout_seconds = 30
"#
        );
        std::fs::write(&config_path, config).expect("write test configuration");
        let cli = Cli::try_parse_from([
            "pbtdl",
            "legal test image",
            "--config",
            config_path.to_str().expect("UTF-8 path"),
            "--auto",
            "--dry-run",
        ])
        .expect("parse CLI");

        run_with_policy(cli, NavigationPolicy::local_test_pages())
            .await
            .expect("local fixture CLI dry run");

        source_server.abort();
        candidate_server.abort();
    }
}
