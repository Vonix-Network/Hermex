use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use hermes_agent_rs::skills_citation as cite;
use hermes_agent_rs::skills_cohort as cohort;
use hermes_agent_rs::skills_report_export as export;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hermes-skills-v105-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cohort_normalize_cells_and_resource_keys() {
    assert_eq!(cohort::normalize("Acme  Corp."), "acme corp");
    assert_eq!(cohort::normalize("  Café—Labs  "), "café labs");
    assert!(cohort::same_value("New York", "new   york"));
    assert!(!cohort::same_value("NYC", "New York"));
    assert_eq!(cohort::cell("a|b"), "a\\|b");
    assert_eq!(cohort::cell("line\nbreak"), "line break");

    let key = cohort::resource_key("HTTPS://Example.COM:443/a/../b%7e?x=1#frag").unwrap();
    assert_eq!(key.0, "https");
    assert_eq!(key.1, "example.com");
    assert_eq!(key.2, 443);
    assert_eq!(key.3, "/b~");
    assert_eq!(key.4, "x=1");
    assert!(cohort::resource_key("ftp://example.com/x").is_err());
    assert!(cohort::resource_key("https://example.com/%zz").is_err());

    let a = cohort::resource_key("https://example.com:443/page/").unwrap();
    let b = cohort::resource_key("https://EXAMPLE.com/page/#top").unwrap();
    assert_eq!(a, b);
    let c = cohort::resource_key("https://example.com/page").unwrap();
    assert_ne!(
        a, c,
        "trailing slash is significant in RFC 3986 resource keys"
    );
}

#[test]
fn cohort_run_reconciles_aliases_and_retries() {
    let dir = temp_dir("cohort");
    let cohort_path = dir.join("cohort.json");
    let result_path = dir.join("results.jsonl");
    fs::write(
        &cohort_path,
        serde_json::to_string(&json!({
            "intent": "map market leaders",
            "entities": [
                {"id": "e1", "name": "Acme Corp", "aliases": ["Acme"]},
                {"id": "e2", "name": "Beta Labs"}
            ],
            "required_fields": ["hq"],
            "maturity_levels": ["strong", "weak"],
            "evidence_floor": 2
        }))
        .unwrap(),
    )
    .unwrap();
    let lines = [
        json!({"entity": "Acme", "status": "ok", "fields": {"hq": "NYC"},
               "sources": ["https://a.test/x", "https://A.test/x"], "maturity": "Strong"}),
        json!({"entity": "Acme Corp", "status": "ok", "fields": {"hq": "New York"},
               "sources": ["https://b.test/y"]}),
        json!({"entity": "Beta Labs", "status": "error", "error": "timeout"}),
        json!({"entity": "Gamma", "status": "ok"}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(&result_path, lines).unwrap();

    let (loaded, payload, rows, unmatched, retry) =
        cohort::run(&cohort_path, &[result_path.clone()]).unwrap();
    assert_eq!(loaded.entities.len(), 2);
    let e1 = rows.iter().find(|row| row.entity.id == "e1").unwrap();
    // a.test/x and a.test/x/ are one resource; b.test/y adds the second.
    assert_eq!(e1.sources.len(), 2);
    assert_eq!(e1.status, cohort::COMPLETE);
    assert_eq!(e1.matched_as.len(), 2);
    assert_eq!(e1.conflicts.len(), 1);
    let e2 = rows.iter().find(|row| row.entity.id == "e2").unwrap();
    assert_eq!(e2.status, "failed");
    assert_eq!(unmatched.len(), 1);
    assert_eq!(payload["off_cohort"], json!(["Gamma"]));
    assert_eq!(payload["totals"]["complete"], json!(1));
    assert_eq!(payload["totals"]["unresolved"], json!(1));
    assert_eq!(payload["totals"]["alias_merges"], json!(1));
    assert_eq!(payload["totals"]["by_reason"]["failed"], json!(1));

    let markdown = cohort::render_markdown(&rows, &payload["totals"], &loaded, &unmatched);
    assert!(markdown.contains("1/2 entities complete"));
    assert!(markdown.contains("Off-cohort results (not counted): Gamma"));

    let retry_entities = retry["entities"].as_array().unwrap();
    assert_eq!(retry_entities.len(), 1);
    assert_eq!(retry_entities[0]["id"], json!("e2"));
    assert_eq!(retry_entities[0]["retry_reason"], json!("failed"));
    let hint = cohort::retry_hint(&retry, &dir.join("retry.json"), &loaded);
    assert!(hint.contains("1 entity"));
    assert!(hint.contains("parallel-cli enrich run"));

    fs::remove_dir_all(dir).ok();
}

#[test]
fn citation_ledger_sources_reads_and_verification() {
    let dir = temp_dir("ledger");
    let ledger = dir.join("ledger.json");
    let added = cite::add_sources(
        &ledger,
        &[
            "https://example.com/a/".to_owned(),
            "https://example.com/a#section".to_owned(),
            "https://example.com/b".to_owned(),
        ],
        Some("Example title"),
        Some("2026-01-02"),
    )
    .unwrap();
    assert_eq!(added.len(), 3);
    assert_eq!(added[0]["id"], json!(1));
    assert_eq!(added[1]["id"], json!(1));
    assert_eq!(added[2]["id"], json!(2));
    assert_eq!(added[0]["url"], json!("https://example.com/a"));

    let data = cite::load_ledger(&ledger).unwrap();
    assert_eq!(data["sources"].as_array().unwrap().len(), 2);

    cite::record_reads(
        &ledger,
        &[
            (
                "https://example.com/a".to_owned(),
                "retrieved".to_owned(),
                String::new(),
            ),
            (
                "https://missing.test/".to_owned(),
                "retrieved".to_owned(),
                String::new(),
            ),
        ],
        "fetch",
    )
    .unwrap();
    let data = cite::load_ledger(&ledger).unwrap();
    assert_eq!(data["sources"][0]["reads"][0]["state"], json!("retrieved"));
    assert!(cite::fully_read(&data["sources"][0]));
    assert!(!cite::fully_read(&data["sources"][1]));
    assert_eq!(
        cite::read_badge(&data["sources"][1]),
        "read state not recorded"
    );
    assert_eq!(cite::read_badge(&data["sources"][0]), "retrieved");

    let sources = data["sources"].as_array().unwrap().clone();
    let md = cite::render_sources(&sources, "markdown", None);
    assert!(md.starts_with("## Sources\n\n[1] https://example.com/a — Example title"));
    assert!(md.contains("[2] https://example.com/b"));
    let only: BTreeSet<u64> = [2u64].into_iter().collect();
    assert_eq!(
        cite::render_sources(&sources, "plain", Some(&only)),
        "Sources:\n[2] https://example.com/b — Example title"
    );
    assert!(cite::render_sources(&sources, "footnotes", None)
        .contains("[^1]: https://example.com/a — Example title"));
    let bib = cite::render_sources(&sources, "bibtex", None);
    assert!(bib.contains("@misc{source1,"));
    assert!(bib.contains("note = {Accessed 2026-01-02}"));

    let draft = "A claim [1].\n\n## Sources\n\n[1] https://example.com/a — Example title\n";
    let (prose, listed) = cite::split_draft(draft);
    assert_eq!(prose, "A claim [1].\n");
    assert_eq!(
        listed.get(&1).map(String::as_str),
        Some("https://example.com/a")
    );
    assert_eq!(cite::cited_ids(draft), [1u64].into_iter().collect());
    assert_eq!(cite::strip_sources_block(draft), "A claim [1].\n");

    let (code, errors, warnings) = cite::verify_text(draft, &sources, false, None, false);
    assert_eq!(code, 0, "errors: {errors:?}");
    assert!(errors.is_empty());
    assert!(warnings[0].starts_with("stats:"));
    assert!(warnings
        .iter()
        .any(|w| w.contains("registered in the ledger but not cited")));

    let bad = "A claim [3].\n";
    let (code, errors, _) = cite::verify_text(bad, &sources, false, None, false);
    assert_eq!(code, 1);
    assert!(errors.iter().any(|e| e.contains("[3]")), "{errors:?}");

    fs::remove_dir_all(dir).ok();
}

#[test]
fn citation_provenance_classes_origins_claims_and_redaction() {
    let mut entries: BTreeMap<u64, Value> = BTreeMap::new();
    entries.insert(
        1,
        json!({"id": 1, "url": "https://example.com/a", "title": "Report", "reads": [
            {"state": "retrieved", "via": "fetch", "note": "", "at": "2026-01-01"}
        ]}),
    );
    entries.insert(
        2,
        json!({"id": 2, "url": "https://mirror.test/a", "reads": [
            {"state": "partial", "via": "fetch", "note": "", "at": "2026-01-01"}
        ]}),
    );
    assert_eq!(cite::origin_root(&entries, 2), 2);
    let err = cite::set_origin(&mut entries, &[2], 1, Some("one")).unwrap_err();
    assert!(err.contains("at least two words"));
    cite::set_origin(&mut entries, &[2], 1, Some("same underlying report")).unwrap();
    assert_eq!(cite::origin_root(&entries, 2), 1);
    assert_eq!(
        entries[&2]["origin_reason"],
        json!("same underlying report")
    );

    let mut first = entries[&1].clone();
    let err = cite::set_class(&mut first, "primary", Some("short")).unwrap_err();
    assert!(err.contains("at least two words"));
    cite::set_class(&mut first, "primary", Some("official filings and records")).unwrap();
    assert_eq!(first["class"]["name"], json!("primary"));
    entries.insert(1, first);

    let mut data = json!({
        "version": 1,
        "sources": entries.values().cloned().collect::<Vec<_>>(),
        "claims": []
    });
    let claim = cite::add_claim(
        &mut data,
        "Which   figure is authoritative?",
        &[1, 2],
        Some("the two reports disagree"),
    )
    .unwrap();
    assert_eq!(claim["id"], json!("C1"));
    assert_eq!(claim["accounts"], json!([1, 2]));
    let err = cite::resolve_claim(&mut data, "C1", 3, Some("not an account here")).unwrap_err();
    assert!(err.contains("not one of C1's accounts"));
    let resolved =
        cite::resolve_claim(&mut data, "c1", 2, Some("primary source settles it")).unwrap();
    assert_eq!(resolved["status"], json!("resolved"));

    let limitations = cite::render_limitations(&data, None, None);
    assert!(limitations.contains("## Source limitations"));
    assert!(limitations.contains("Independent origins: 1 across 2 source(s)."));
    assert!(limitations.contains("primary 1 origin(s)"));
    assert!(limitations.contains("same underlying report"));

    let receipt = cite::render_receipt(&data, Some(&[1u64].into_iter().collect()));
    assert!(receipt.contains("## Inputs used"));
    assert!(receipt.contains("(cited)"));
    assert!(receipt.contains("retrieved"));

    assert_eq!(
        cite::redact_url("https://user:pass@example.com/p?token=abc&x=1#sig=zzz"),
        "https://example.com/p?token=REDACTED&x=1#sig=REDACTED"
    );
    assert_eq!(cite::redact_url("/home/me/secret.txt"), "[local path]");
    assert_eq!(
        cite::redact_text("see [doc](/home/me/a.txt) now"),
        "see doc now"
    );
    assert_eq!(
        cite::display_name(
            &json!({"kind": "private", "alias": "notes at /home/me/x", "url": "/home/me/x"})
        ),
        "notes at [local path]"
    );
    assert!(cite::require_reason(Some("  two words "), "x").is_ok());
    assert!(cite::require_reason(Some("one"), "x").is_err());
}

#[test]
fn citation_report_fragments_merge_rewrite_and_publish() {
    let dir = temp_dir("report");
    let report = dir.join("report");
    fs::create_dir_all(&report).unwrap();
    let worker_path = cite::report_ledger_path(&report, Some("worker-a")).unwrap();
    assert_eq!(
        worker_path,
        report.join(".citations/fragments/worker-a.json")
    );
    assert!(cite::report_ledger_path(&report, Some("bad/name")).is_err());
    cite::add_sources(
        &worker_path,
        &["https://example.com/report".to_owned()],
        Some("Example report"),
        Some("2026-02-03"),
    )
    .unwrap();
    let mapping = cite::merge_fragments(&report).unwrap();
    assert_eq!(mapping["worker-a"][&1], 1);

    let canonical = cite::load_ledger(&cite::report_ledger_path(&report, None).unwrap()).unwrap();
    assert_eq!(
        canonical["sources"][0]["url"],
        json!("https://example.com/report")
    );

    let draft_path = dir.join("draft.md");
    fs::write(&draft_path, "A finding [1].\n").unwrap();
    let local_map = mapping["worker-a"].clone();
    let message = cite::rewrite_worker_draft(&report, "worker-a", &draft_path, &local_map).unwrap();
    assert!(message.contains("citations rewritten"));
    assert_eq!(fs::read_to_string(&draft_path).unwrap(), "A finding [1].\n");
    let again = cite::rewrite_worker_draft(&report, "worker-a", &draft_path, &local_map).unwrap();
    assert!(again.contains("already rewritten"));

    let published = cite::compose_publication(
        &canonical,
        "# Draft\n\nA finding [1].\n\n## Sources\n\n[1] https://example.com/report — Example report\n",
        "markdown",
        true,
        true,
        false,
    );
    assert!(published.starts_with("# Draft\n\nA finding [1].\n\n## Sources"));
    assert!(published.contains("## Source limitations"));
    assert!(published.contains("## Inputs used"));
    assert!(published.ends_with('\n'));

    let out = dir.join("out.md");
    let errors = cite::publish(
        &canonical,
        "# Draft\n\nA finding [1].\n\n## Sources\n\n[1] https://example.com/report — Example report\n",
        &out,
        "markdown",
        false,
        false,
    )
    .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    let written = fs::read_to_string(&out).unwrap();
    assert!(written.contains("A finding [1]."));
    assert!(written.contains("## Sources"));

    let bad_out = dir.join("bad.md");
    let errors = cite::publish(
        &canonical,
        "# Draft\n\nA finding [9].\n",
        &bad_out,
        "markdown",
        false,
        false,
    )
    .unwrap();
    assert!(!errors.is_empty());
    assert!(!bad_out.exists());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn citation_sources_helpers_attach_quote_and_events() {
    let dir = temp_dir("sources");
    let ledger = dir.join("ledger.json");
    cite::add_sources(
        &ledger,
        &["https://example.com/page".to_owned()],
        Some("Page"),
        None,
    )
    .unwrap();
    let updated = cite::attach_quote(
        &ledger,
        1,
        "Quoted   sentence here.",
        "Intro. Quoted sentence here. Outro.",
    )
    .unwrap();
    assert_eq!(
        updated["quotes"][0]["text"],
        json!("Quoted   sentence here.")
    );
    assert!(cite::attach_quote(&ledger, 1, "not present", "Intro only.").is_err());
    assert!(cite::quote_in_evidence(
        "Quoted sentence",
        "Intro. Quoted\nsentence."
    ));

    let urls = cite::urls_from_json(&json!([
        {"url": "https://a.test/x", "title": " A ", "id": 1},
        ["https://b.test/y", "B"]
    ]));
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].0, "https://a.test/x");
    assert_eq!(urls[0].1, " A ");

    let events = cite::read_events_from_json(&json!([
        {"url": "https://a.test/x", "content": "page text", "state": "retrieved", "note": "ok"},
        {"url": "https://b.test/y", "fetch_state": "partial", "title": "ignored"}
    ]));
    assert!(events
        .iter()
        .any(|(url, state, _)| url == "https://a.test/x" && state == "retrieved"));
    assert!(cite::resolve_ledger_path(None, None, Some("w")).is_err());
    assert_eq!(
        cite::parse_only(Some("2, 4")),
        Some([2u64, 4].into_iter().collect())
    );
    assert_eq!(cite::parse_only(None), None);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn report_parse_sources_evidence_and_problems() {
    let sources = vec![json!({
        "id": 1,
        "url": "https://example.com/report",
        "title": "Report",
        "quotes": [{"text": "Line one\nLine two"}]
    })];
    let rendered = cite::render_sources(&sources, "evidence", None);
    let doc = format!("# Title\n\nClaim [1] and **bold**.\n\n{rendered}\n");
    let report = export::parse_report(&doc);
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.cited_ids(), vec![1]);
    assert!(export::missing_sources(&report).is_empty());
    assert_eq!(report.sources[&1].url, "https://example.com/report");
    assert_eq!(report.sources[&1].quotes.len(), 1);
    assert!(report.sources[&1].quotes[0].contains("Line one"));
    assert!(report.sources[&1].quotes[0].contains("Line two"));

    let bad = export::parse_report("Claim [2].\n\n[broken](relative/path)\n");
    assert_eq!(export::missing_sources(&bad), vec![2]);
    assert!(
        bad.problems
            .iter()
            .any(|problem| problem.contains("HTTP(S) links")),
        "{:?}",
        bad.problems
    );

    let table = export::parse_report("| A | B |\n|---|---|\n| 1 | 2 |\n");
    assert!(table.problems.is_empty(), "{:?}", table.problems);
    assert_eq!(table.blocks.len(), 1);
}

#[test]
fn report_export_plan_preflight_and_refusals() {
    let dir = temp_dir("export-plan");
    let source = dir.join("brief.md");
    fs::write(
        &source,
        "# Brief\n\nA claim [1].\n\n## Sources\n\n[1] https://example.com — Example\n",
    )
    .unwrap();

    let (codes, _) = export::preflight_codes(&["md".to_owned()], false);
    assert!(codes.is_empty());
    let (codes, _) = export::preflight_codes(&["docx".to_owned(), "pdf".to_owned()], true);
    assert_eq!(codes["docx"], "documents_env_missing");
    assert_eq!(codes["pdf"], "documents_env_missing");

    let ok_plan = export::plan(&source, &["md".to_owned()], false);
    assert_eq!(ok_plan["ok"], json!(true));
    assert_eq!(ok_plan["writes"], json!(["brief.md", "brief.export.json"]));
    assert_eq!(ok_plan["reads"], json!([]));
    assert_eq!(ok_plan["unavailable_codes"], json!({}));

    let docx_plan = export::plan(&source, &["docx".to_owned()], false);
    assert_eq!(docx_plan["ok"], json!(false));
    assert_eq!(
        docx_plan["unavailable_codes"]["docx"],
        json!("documents_env_missing")
    );

    let missing_plan = export::plan(&dir.join("nope.md"), &["md".to_owned()], false);
    assert_eq!(missing_plan["ok"], json!(false));

    let broken = dir.join("broken.md");
    fs::write(&broken, "A claim [4].\n").unwrap();
    let (value, code) = export::export(
        &broken,
        &dir.join("out-broken"),
        &["md".to_owned()],
        false,
        None,
        false,
        false,
    );
    assert_eq!(code, 2);
    assert_eq!(value["ok"], json!(false));
    assert!(value["error"].as_str().unwrap().contains("[4]"));
    assert!(!dir.join("out-broken").exists());

    let image_report = export::parse_report("![chart](chart.png)\n");
    let problems = export::image_problems(&image_report, Some(&dir));
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("file not found beside the report"));

    let escaping = export::parse_report("![chart](../chart.png)\n");
    assert!(escaping.problems.is_empty(), "{:?}", escaping.problems);
    let (value, code) = export::export(
        &source,
        &dir.join("out-esc"),
        &["md".to_owned()],
        false,
        None,
        false,
        false,
    );
    assert_eq!(code, 0);
    assert_eq!(value["outputs"]["md"]["verified"], json!(true));
    let (value, code) = export::export(
        &escaping_src(&dir),
        &dir.join("out-escape"),
        &["md".to_owned()],
        false,
        None,
        false,
        false,
    );
    assert_eq!(code, 2, "{value}");
    assert!(!dir.join("out-escape").exists());

    fs::remove_dir_all(dir).ok();
}

fn escaping_src(dir: &Path) -> PathBuf {
    let path = dir.join("escape.md");
    fs::write(&path, "![chart](../chart.png)\n").unwrap();
    path
}

#[test]
fn report_export_markdown_outputs_manifest_images_and_unavailable() {
    let dir = temp_dir("export-md");
    let source = dir.join("brief.md");
    fs::write(
        &source,
        "# Brief\n\nA claim [1].\n\n![chart](chart.png)\n\n## Sources\n\n[1] https://example.com — Example\n",
    )
    .unwrap();
    // Minimal PNG: signature followed by an IEND chunk.
    let png: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae,
        0x42, 0x60, 0x82,
    ];
    fs::write(dir.join("chart.png"), &png).unwrap();

    let out = dir.join("delivery");
    let (value, code) = export::export(
        &source,
        &out,
        &["md".to_owned()],
        false,
        Some(&dir),
        false,
        false,
    );
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["outputs"]["md"]["verified"], json!(true));
    assert!(out.join("brief.md").is_file());
    assert!(out.join("brief.export.json").is_file());
    assert_eq!(
        fs::read(out.join("brief.md")).unwrap(),
        fs::read(&source).unwrap()
    );
    assert_eq!(fs::read(out.join("chart.png")).unwrap(), png);
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(out.join("brief.export.json")).unwrap()).unwrap();
    assert_eq!(manifest["outputs"]["md"]["path"], json!("brief.md"));
    assert!(value["snapshot_sha256"].as_str().unwrap().len() == 64);

    // A second export into the same folder lands in a fresh subfolder.
    let (value, code) = export::export(
        &source,
        &out,
        &["md".to_owned()],
        false,
        Some(&dir),
        false,
        false,
    );
    assert_eq!(code, 0, "{value}");
    let second = PathBuf::from(value["out_dir"].as_str().unwrap());
    assert_ne!(second, out);
    assert!(second.join("brief.md").is_file());

    // --fresh refuses an existing directory.
    let (value, code) = export::export(
        &source,
        &out,
        &["md".to_owned()],
        false,
        Some(&dir),
        true,
        false,
    );
    assert_eq!(code, 2);
    assert!(value["error"].as_str().unwrap().contains("already exists"));

    // docx-only with require_all is unavailable without writing anything.
    let refusal_target = dir.join("docx-only");
    let (value, code) = export::export(
        &source,
        &refusal_target,
        &["docx".to_owned()],
        true,
        Some(&dir),
        false,
        false,
    );
    assert_eq!(code, 3);
    assert_eq!(
        value["unavailable_codes"]["docx"],
        json!("documents_env_missing")
    );
    assert!(!refusal_target.exists());

    // md + docx without require_all exports md and reports docx unavailable.
    let mixed = dir.join("mixed");
    let (value, code) = export::export(
        &source,
        &mixed,
        &["md".to_owned(), "docx".to_owned()],
        false,
        Some(&dir),
        false,
        false,
    );
    assert_eq!(code, 0, "{value}");
    assert!(value["unavailable"]["docx"]
        .as_str()
        .unwrap()
        .contains("python-docx"));
    assert!(mixed.join("brief.md").is_file());

    // A corrupt PNG is refused before publishing.
    fs::write(dir.join("chart.png"), b"not a png").unwrap();
    let corrupt_target = dir.join("corrupt");
    let (value, code) = export::export(
        &source,
        &corrupt_target,
        &["md".to_owned()],
        false,
        Some(&dir),
        false,
        false,
    );
    assert_eq!(code, 2, "{value}");
    assert!(value["error"].as_str().unwrap().contains("incomplete PNG"));
    assert!(!corrupt_target.exists());

    fs::remove_dir_all(dir).ok();
}
