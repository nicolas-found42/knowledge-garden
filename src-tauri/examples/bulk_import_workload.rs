//! Reproducible bulk-import workload for the bounded-import budgets in #33.
//! It drives only the public Application boundary and prints one JSON record.
use knowledge_garden::application::{
    collection::{CollectionAxis, CollectionGroupRequest, CollectionMemberRequest},
    Application, PageSearchMode, PageSearchRequest,
};
use knowledge_garden::background::{spawn_worker, BackgroundControl};
use knowledge_garden::extraction::LocalExtractor;
use knowledge_garden::semantic::{
    EntityDraft, EvidenceDraft, FactDraft, KnowledgeDraft, ProviderError, SemanticProvider,
};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

const FACTS_PER_SOURCE: usize = 12;

/// Deterministic stand-in for remote semantics so throughput measures the
/// application's own bounded work instead of provider latency.
struct RecordedWorkloadProvider(AtomicUsize);

impl SemanticProvider for RecordedWorkloadProvider {
    fn form_knowledge(&self, text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = text.lines().next().unwrap_or("").trim();
        // Long reports can span provider requests with overlapping context.
        // Only the chunk with the report heading owns the event and facts.
        if !quote.starts_with("Bulk report ") {
            return Ok(KnowledgeDraft::default());
        }
        let start = text.find(quote).unwrap_or(0);
        let evidence = EvidenceDraft {
            quote: quote.into(),
            byte_start: start,
            byte_end: start + quote.len(),
            origin: "observed".into(),
            qualifier: None,
            offset_basis: None,
            source_location: None,
        };
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "event".into(),
                label: quote.into(),
                evidence: evidence.clone(),
            }],
            facts: text
                .lines()
                .skip(1)
                .take(FACTS_PER_SOURCE)
                .enumerate()
                .map(|(index, line)| {
                    let start = text.find(line).expect("generated line");
                    FactDraft {
                        subject: quote.into(),
                        property: format!("measurement_{index}"),
                        value: line.into(),
                        evidence: EvidenceDraft {
                            quote: line.into(),
                            byte_start: start,
                            byte_end: start + line.len(),
                            ..evidence.clone()
                        },
                        record_key: None,
                    }
                })
                .collect(),
            ..KnowledgeDraft::default()
        })
    }
}

fn peak_rss_bytes() -> std::io::Result<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the supplied record on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let peak = unsafe { usage.assume_init() }.ru_maxrss as u64;
    Ok(if cfg!(target_os = "macos") {
        peak
    } else {
        peak * 1024
    })
}

fn percentile(samples: &[u128], p: usize) -> u128 {
    samples[(samples.len() * p).div_ceil(100) - 1]
}

fn report_body(index: usize) -> String {
    let lines = match index % 10 {
        0 => 400,
        1..=6 => 40,
        _ => FACTS_PER_SOURCE,
    };
    let mut body = format!("Bulk report {index}.\n");
    for line in 0..lines {
        body.push_str(&format!(
                "Observation {index}-{line} at Riverside; measurement {line} recorded for the bulk workload.\n"
            ));
    }
    body
}

/// Mixed sizes so a single large file cannot dominate the throughput figure.
fn build_corpus(root: &Path, files: usize) -> Result<u64, Box<dyn std::error::Error>> {
    fs::create_dir_all(root)?;
    let mut bytes = 0;
    for index in 0..files {
        let path = root.join(format!("report-{index:06}.txt"));
        let body = report_body(index);
        use std::io::Write;
        fs::File::create_new(path)?.write_all(body.as_bytes())?;
        bytes += body.len() as u64;
    }
    Ok(bytes)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let collection = PathBuf::from(args.get(1).ok_or("missing collection path")?);
    let incoming = PathBuf::from(args.get(2).ok_or("missing corpus path")?);
    let files: usize = args
        .get(3)
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(2000);
    let background = match args.get(4).map(String::as_str) {
        None => false,
        Some("--background") if args.len() == 5 => true,
        _ => return Err("optional fourth argument must be --background".into()),
    };
    if collection.exists() && fs::read_dir(&collection)?.next().is_some() {
        return Err("the workload requires an empty collection".into());
    }

    if files == 0 || (incoming.exists() && fs::read_dir(&incoming)?.next().is_some()) {
        return Err("provide a positive count and an empty corpus directory".into());
    }
    fs::create_dir_all(&collection)?;
    fs::create_dir_all(&incoming)?;
    let collection = collection.canonicalize()?;
    let incoming = incoming.canonicalize()?;
    if collection.starts_with(&incoming) || incoming.starts_with(&collection) {
        return Err("use separate collection and corpus directories".into());
    }
    let corpus_bytes = build_corpus(&incoming, files)?;

    let provider = Arc::new(RecordedWorkloadProvider(AtomicUsize::new(0)));
    let open = || {
        Application::open_with_providers(&collection, provider.clone(), Arc::new(LocalExtractor))
    };
    let mut app = open()?;
    app.watch_directory(&incoming)?;

    let shared = Arc::new(Mutex::new(app));
    let control = BackgroundControl::new(true);
    let import_started = Instant::now();
    let worker = if background {
        Some(spawn_worker(
            Arc::clone(&shared),
            provider.clone(),
            control.clone(),
            Duration::from_secs(5),
        )?)
    } else {
        None
    };
    let mut turns = 0u64;
    let mut lock_waits = Vec::new();
    let mut overlapping_reads = 0usize;
    let mut navigation_samples = Vec::new();
    let mut searches = Vec::new();
    let mut opens = Vec::new();
    let mut workers = Vec::new();
    let mut watch_time = std::time::Duration::ZERO;
    let mut semantic_time = std::time::Duration::ZERO;
    let mut expansions = Vec::new();
    let mut watch_complete = false;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        loop {
            if background {
                std::thread::sleep(Duration::from_millis(100));
            }
            let queued = Instant::now();
            let working = background && control.status().phase == "working";
            let mut app = shared.lock().map_err(|_| "worker lost collection lock")?;
            let waited = queued.elapsed();
            if background {
                let status = control.status();
                turns = status.completed_turns;
                if let Some(issue) = status.last_issue {
                    return Err(issue.into());
                }
            } else {
                turns += 1;
                let started = Instant::now();
                if !watch_complete {
                    app.reconcile_watched_directories(4)?;
                    watch_time += started.elapsed();
                }
                let semantic = Instant::now();
                app.resume_due_semantic_jobs()?;
                semantic_time += semantic.elapsed();
                workers.push(started.elapsed().as_micros());
            }
            let watch = app
                .list_watched_directories()?
                .into_iter()
                .next()
                .ok_or("the watched directory disappeared")?;
            if watch.state == "unavailable" {
                return Err(format!("watch failed: {:?}", watch.detail).into());
            }
            let search_started = Instant::now();
            let results = app.search_pages(PageSearchRequest {
                query: "Riverside".into(),
                ..PageSearchRequest::default()
            })?;
            searches.push(search_started.elapsed().as_micros());
            if let Some(page) = results.pages.first() {
                let open_started = Instant::now();
                app.open_source(&page.source_id)?;
                opens.push(open_started.elapsed().as_micros());
                if background {
                    lock_waits.push(waited.as_micros());
                    overlapping_reads += usize::from(working);
                }
                let delay = if background { waited } else { Duration::ZERO };
                navigation_samples.push((delay + search_started.elapsed()).as_micros());
            }
            let start = Instant::now();
            let groups = app.collection_groups(CollectionGroupRequest {
                axis: CollectionAxis::Format,
                ..Default::default()
            })?;
            if let Some(group) = groups.groups.first() {
                let members = app.collection_members(CollectionMemberRequest {
                    group_id: group.group_id.clone(),
                    revision: Some(groups.revision),
                    offset: 0,
                })?;
                if members.items.is_empty() || members.changed {
                    return Err("group changed during expansion".into());
                }
                expansions.push(start.elapsed().as_micros());
            }
            watch_complete |= watch.state == "watching" && watch.processed_files >= files as u64;
            // The counter increments in the provider, ahead of durable publication.
            // Wait for the worker to finish its turn before asking it to stop.
            if watch_complete
                && provider.0.load(Ordering::Relaxed) >= files
                && (!background || control.status().phase == "waiting")
                && app
                    .search_pages(PageSearchRequest {
                        processing_status: Some("pending".into()),
                        ..Default::default()
                    })?
                    .pages
                    .is_empty()
            {
                break;
            }
            if turns as usize > files.saturating_mul(2).saturating_add(100)
                || worker.as_ref().is_some_and(|worker| worker.is_finished())
            {
                return Err("the watched import did not finish".into());
            }
        }
        Ok(())
    })();
    let import_elapsed = import_started.elapsed();
    if let Some(worker) = worker {
        control.stop();
        worker.join().map_err(|_| "background worker panicked")?;
    }
    result?;
    let mut app = Arc::try_unwrap(shared)
        .map_err(|_| "collection still in use")?
        .into_inner()
        .map_err(|_| "collection lock poisoned")?;
    lock_waits.sort_unstable();

    let mut sources = 0usize;
    let mut facts = 0usize;
    let mut offset = 0usize;
    loop {
        let page = app.list_sources(offset)?;
        for summary in &page.sources {
            let source = app.open_source(&summary.source_id)?;
            if source.info.semantic_state != "complete" || source.knowledge_pages.len() != 1 {
                return Err(format!(
                    "{} failed to publish: {} {:?}",
                    source.info.title, source.info.semantic_state, source.info.semantic_error
                )
                .into());
            }
            let knowledge = app.open_knowledge_page(&source.knowledge_pages[0].page_id)?;
            let (yaml, _) = knowledge
                .markdown
                .trim_start_matches("---\n")
                .split_once("\n---\n")
                .ok_or("missing page properties")?;
            let header: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml)?;
            let rows = header["facts"].as_sequence().ok_or("missing facts")?;
            if rows.len() != FACTS_PER_SOURCE
                || rows.iter().any(|fact| {
                    fact["supports"][0]["source_id"].as_str() != Some(&summary.source_id)
                })
            {
                return Err("fact count or source support mismatch".into());
            }
            facts += rows.len();
        }
        sources += page.sources.len();
        match page.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    if sources != files {
        return Err(format!("expected {files} sources, imported {sources}").into());
    }

    // A newer revision of a processed source must be retained as a second
    // version without a full reimport.
    let revision_name = "report-000000";
    let mut revised_source = None;
    let mut find_offset = 0usize;
    loop {
        let page = app.list_sources(find_offset)?;
        if let Some(source) = page
            .sources
            .into_iter()
            .find(|source| source.title == revision_name)
        {
            revised_source = Some(source.source_id);
            break;
        }
        match page.next_offset {
            Some(next) => find_offset = next,
            None => break,
        }
    }
    let revised_source =
        revised_source.ok_or("the corpus source is missing from the collection")?;
    let revision_path = incoming.join(format!("{revision_name}.txt"));
    let mut revised = fs::read_to_string(&revision_path)?;
    revised.push_str("Revision two records a newer observation for the same report.\n");
    fs::write(&revision_path, revised)?;
    let update_started = Instant::now();
    let mut versions = 0usize;
    for _ in 0..files.saturating_add(100) {
        app.reconcile_watched_directories(4)?;
        app.resume_due_semantic_jobs()?;
        let current = app.open_source(&revised_source)?;
        versions = current.info.versions_seen.len();
        if versions >= 2
            && current.info.semantic_state == "complete"
            && current.info.pending_version_id.is_none()
        {
            break;
        }
    }
    let update_elapsed = update_started.elapsed();
    if versions < 2
        || app
            .open_source(&revised_source)?
            .info
            .pending_version_id
            .is_some()
    {
        return Err("the newer revision was not retained as a second version".into());
    }

    let refresh_started = Instant::now();
    app.rebuild_index()?;
    let refresh_elapsed = refresh_started.elapsed();
    let sample = app.open_source(&revised_source)?;
    let page_id = sample
        .knowledge_pages
        .first()
        .ok_or("missing published page")?
        .page_id
        .clone();
    let markdown = app.open_knowledge_page(&page_id)?.markdown;
    drop(app);
    let started = Instant::now();
    let app = open()?;
    let startup = started.elapsed();
    if app.open_knowledge_page(&page_id)?.markdown != markdown {
        return Err("normal startup changed sample".into());
    }
    drop(app);
    // This run owns a fresh collection. Move only its caches out of the way.
    let saved = tempfile::tempdir_in(collection.parent().ok_or("missing collection parent")?)?;
    fs::rename(collection.join(".derived"), saved.path().join("previous"))?;
    let started = Instant::now();
    let mut app = open()?;
    let cold = started.elapsed();
    let restored = app.open_source(&revised_source)?;
    if restored.info.page_id != sample.info.page_id
        || restored.info.versions_seen.len() != versions
        || app.open_knowledge_page(&page_id)?.markdown != markdown
        || app
            .search_pages(PageSearchRequest {
                query: "Riverside".into(),
                ..Default::default()
            })?
            .pages
            .is_empty()
    {
        return Err("cold rebuild changed sample or lost keyword search".into());
    }
    let meaning_us = if std::env::var_os("KNOWLEDGE_GARDEN_MEANING_ASSETS").is_some() {
        let started = Instant::now();
        let results = app.search_pages(PageSearchRequest {
            query: "Observation 0-0 at Riverside; measurement 0 recorded for the bulk workload."
                .into(),
            mode: PageSearchMode::Meaning,
            ..Default::default()
        })?;
        if results.meaning_search_status != "ready" || results.pages.is_empty() {
            return Err(format!(
                "meaning search returned {} pages with status {}",
                results.pages.len(),
                results.meaning_search_status
            )
            .into());
        }
        Some(started.elapsed().as_micros())
    } else {
        None
    };

    if opens.is_empty() || expansions.is_empty() {
        return Err("No searchable page was opened during the workload".into());
    }
    navigation_samples.sort_unstable();
    opens.sort_unstable();
    searches.sort_unstable();
    workers.sort_unstable();
    expansions.sort_unstable();
    let record = json!({
        "files": files,
        "corpus_bytes": corpus_bytes,
        "import_seconds": import_elapsed.as_secs_f64(),
        "sources_per_second": files as f64 / import_elapsed.as_secs_f64(),
        "bytes_per_second": corpus_bytes as f64 / import_elapsed.as_secs_f64(),
        "background_worker": background,
        "reads_started_during_worker_turn": background.then_some(overlapping_reads),
        "reader_lock_wait_p95_us": background.then(|| percentile(&lock_waits,95)),
        "worker_turns": turns,
        "watch_seconds": (!background).then_some(watch_time.as_secs_f64()),
        "semantic_seconds": (!background).then_some(semantic_time.as_secs_f64()),
        "concurrent_navigation_samples": navigation_samples.len(),
        "concurrent_navigation_p50_us": percentile(&navigation_samples,50),
        "concurrent_navigation_p95_us": percentile(&navigation_samples,95),
        "concurrent_search_samples": searches.len(),
        "search_p95_us": percentile(&searches,95),
        "open_p95_us": percentile(&opens,95),
        "worker_p50_us": (!background).then(|| percentile(&workers,50)),
        "worker_p95_us": (!background).then(|| percentile(&workers,95)),
        "incremental_update_seconds": update_elapsed.as_secs_f64(),
        "published_facts_before_update": facts,
        "synthetic_sources": sources,
        "index_refresh_seconds": refresh_elapsed.as_secs_f64(),
        "startup_seconds": startup.as_secs_f64(),
        "cold_rebuild_seconds": cold.as_secs_f64(),
        "group_expansion_p95_us": percentile(&expansions,95),
        "meaning_search_us": meaning_us,
        "collection_disk_kib": command("du", &["-sk",collection.to_str().ok_or("invalid collection path")?]).split_whitespace().next().and_then(|n|n.parse::<u64>().ok()),
        "peak_rss_bytes": peak_rss_bytes()?,
        "hardware": {
            "model": command("sysctl", &["-n", "hw.model"]),
            "memory_bytes": command("sysctl", &["-n", "hw.memsize"]),
            "macos": command("sw_vers", &["-productVersion"]),
            "build": command("sw_vers", &["-buildVersion"]),
        },
        "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
    });
    println!("{}", serde_json::to_string(&record)?);
    Ok(())
}

fn command(binary: &str, args: &[&str]) -> String {
    std::process::Command::new(binary)
        .args(args)
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

#[test]
fn multi_chunk_report_still_publishes_one_event_with_twelve_supported_facts() {
    use knowledge_garden::application::AcquisitionMethod;
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("large.txt");
    let mut text = report_body(249_990);
    text.push_str(&"Additional observations.\n".repeat(500));
    assert!(text.len() > 32 * 1024);
    fs::write(&input, text).unwrap();
    let provider = Arc::new(RecordedWorkloadProvider(AtomicUsize::new(0)));
    let mut app =
        Application::open_with_semantic_provider(temp.path().join("collection"), provider.clone())
            .unwrap();
    let id = app
        .import_source(&input, AcquisitionMethod::Picker)
        .unwrap()
        .info
        .source_id;
    for _ in 0..4 {
        app.resume_due_semantic_jobs().unwrap();
        if app.open_source(&id).unwrap().info.semantic_state == "complete" {
            break;
        }
    }
    let source = app.open_source(&id).unwrap();
    assert_eq!(
        source.info.semantic_state, "complete",
        "{:?}",
        source.info.semantic_error
    );
    assert_eq!(source.knowledge_pages.len(), 1);
    let page = app
        .open_knowledge_page(&source.knowledge_pages[0].page_id)
        .unwrap();
    let yaml = page
        .markdown
        .trim_start_matches("---\n")
        .split_once("\n---\n")
        .unwrap()
        .0;
    let header: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
    let rows = header["facts"].as_sequence().unwrap();
    assert_eq!(rows.len(), FACTS_PER_SOURCE);
    assert!(rows
        .iter()
        .all(|fact| fact["supports"][0]["source_id"].as_str() == Some(id.as_str())));
    assert_eq!(provider.0.load(Ordering::Relaxed), 1);
}
