use knowledge_garden::{
    application::{
        collection::{CollectionAxis, CollectionGroupRequest, CollectionMemberRequest},
        AcquisitionMethod, Application,
    },
    semantic::{
        EntityDraft, EvidenceDraft, KnowledgeDraft, ProviderError, SemanticProvider,
        SourceUpdateDraft, SourceUpdateRole, TagDraft,
    },
};
use std::{fs, sync::Arc};
struct Topics;
impl SemanticProvider for Topics {
    fn form_knowledge(&self, text: &str) -> Result<KnowledgeDraft, ProviderError> {
        if !text.contains("Maya") {
            return Err(ProviderError::recoverable("Unclassified fixture".into()));
        }
        let evidence = |quote: &str| {
            let start = text.find(quote).unwrap();
            EvidenceDraft {
                quote: quote.into(),
                byte_start: start,
                byte_end: start + quote.len(),
                origin: "recorded fixture".into(),
                qualifier: Some("Location is uncertain".into()),
                offset_basis: None,
                source_location: None,
            }
        };
        let place = if text.contains("Riverside") {
            "Riverside"
        } else {
            "Bay"
        };
        Ok(KnowledgeDraft {
            entities: vec![
                EntityDraft {
                    kind: "person".into(),
                    label: "Maya".into(),
                    evidence: evidence("Maya"),
                },
                EntityDraft {
                    kind: "place".into(),
                    label: place.into(),
                    evidence: evidence(place),
                },
            ],
            tags: ["fieldwork", "water"]
                .into_iter()
                .filter(|tag| text.contains(tag))
                .map(|tag| TagDraft {
                    subject: "Maya".into(),
                    label: tag.into(),
                    evidence: evidence(tag),
                })
                .collect(),
            source_update: Some(SourceUpdateDraft {
                role: SourceUpdateRole::CompleteReplacement,
                evidence: evidence("Maya"),
                certainty: 1.0,
                source_date: None,
                source_date_evidence: None,
                source_date_certainty: 0.0,
                source_revision: None,
                source_revision_evidence: None,
                source_revision_certainty: 0.0,
            }),
            ..Default::default()
        })
    }
}
#[test]
fn overlapping_subject_and_tag_groups_keep_unclassified_sources_and_refresh_from_current_pages() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("report.txt");
    fs::write(&input, "Maya at Riverside #fieldwork #water.").unwrap();
    let mut app =
        Application::open_with_semantic_provider(temp.path().join("collection"), Arc::new(Topics))
            .unwrap();
    let source = app
        .import_source(&input, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let unknown = temp.path().join("unknown.txt");
    fs::write(&unknown, "Unclassified material").unwrap();
    let unknown = app
        .import_source(unknown, AcquisitionMethod::Picker)
        .unwrap();
    let groups = app.collection_groups(Default::default()).unwrap();
    assert!(groups.groups.iter().any(|g| g.label == "Maya"));
    assert!(groups.groups.iter().any(|g| g.label == "Riverside"));
    assert!(groups.groups.iter().any(|g| g.label == "water"));
    for title in ["Maya", "Riverside"] {
        let group = groups.groups.iter().find(|g| g.label == title).unwrap();
        let members = app
            .collection_members(CollectionMemberRequest {
                group_id: group.group_id.clone(),
                offset: 0,
                revision: Some(groups.revision.clone()),
            })
            .unwrap();
        assert!(members
            .items
            .iter()
            .any(|i| i.page_id == source.info.page_id));
    }
    let unclassified = app
        .collection_members(CollectionMemberRequest {
            group_id: "unclassified".into(),
            offset: 0,
            revision: None,
        })
        .unwrap();
    assert!(unclassified
        .items
        .iter()
        .any(|i| i.page_id == unknown.info.page_id));
    let places = app
        .collection_groups(CollectionGroupRequest {
            axis: CollectionAxis::Place,
            ..Default::default()
        })
        .unwrap();
    assert!(places.groups.iter().all(|g| g.label == "Riverside"));
    fs::write(&input, "Maya at Bay #fieldwork.").unwrap();
    app.import_source(&input, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let fresh = app.collection_groups(Default::default()).unwrap();
    assert_ne!(fresh.revision, groups.revision);
    assert!(fresh.groups.iter().any(|g| g.label == "Bay"));
    assert!(!fresh.groups.iter().any(|g| g.label == "water"));
    let changed = app
        .collection_members(CollectionMemberRequest {
            group_id: "unclassified".into(),
            offset: 50,
            revision: Some(groups.revision),
        })
        .unwrap();
    assert!(changed.changed);
    assert!(changed
        .items
        .iter()
        .any(|i| i.page_id == unknown.info.page_id));
    app.rebuild_index().unwrap();
    let rebuilt = app.collection_groups(Default::default()).unwrap();
    assert_eq!(fresh.revision, rebuilt.revision);
    assert!(rebuilt.groups.iter().any(|g| g.label == "Bay"));
}
#[test]
fn collection_members_continue_past_fifty_and_literal_filters_do_not_become_sql() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = Application::open(temp.path().join("collection")).unwrap();
    for i in 0..55 {
        let input = temp.path().join(format!("source-{i}.txt"));
        fs::write(&input, format!("Unclassified item {i}")).unwrap();
        app.import_source(input, AcquisitionMethod::Picker).unwrap();
    }
    let groups = app.collection_groups(Default::default()).unwrap();
    let group = groups
        .groups
        .iter()
        .find(|g| g.group_id == "unclassified")
        .unwrap();
    assert_eq!(group.members, 55);
    let first = app
        .collection_members(CollectionMemberRequest {
            group_id: group.group_id.clone(),
            offset: 0,
            revision: Some(groups.revision.clone()),
        })
        .unwrap();
    assert_eq!(first.items.len(), 50);
    assert_eq!(first.next_offset, Some(50));
    let next = app
        .collection_members(CollectionMemberRequest {
            group_id: group.group_id.clone(),
            offset: 50,
            revision: Some(groups.revision),
        })
        .unwrap();
    assert_eq!(next.items.len(), 5);
    assert!(next.next_offset.is_none());
    assert!(!first
        .items
        .iter()
        .any(|a| next.items.iter().any(|b| a.page_id == b.page_id)));
    let filtered = app
        .collection_groups(CollectionGroupRequest {
            query: "' OR 1=1 --".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(filtered.groups.is_empty());
    let dates = app
        .collection_groups(CollectionGroupRequest {
            axis: CollectionAxis::Date,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(dates.groups[0].label, "Unknown event date");
}

#[test]
fn organization_updates_only_changed_source_memberships_and_rebuilds_without_rewriting_them() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("collection");
    let first_path = temp.path().join("first.txt");
    let second_path = temp.path().join("second.txt");
    fs::write(&first_path, "Maya at Riverside #water.").unwrap();
    fs::write(&second_path, "Maya at Bay #fieldwork.").unwrap();
    let mut app = Application::open_with_semantic_provider(&root, Arc::new(Topics)).unwrap();
    let first = app
        .import_source(&first_path, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let second = app
        .import_source(&second_path, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let audit = rusqlite::Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
    audit.execute_batch("CREATE TABLE group_writes(source_id TEXT); CREATE TRIGGER group_insert AFTER INSERT ON collection_source_pages BEGIN INSERT INTO group_writes VALUES(NEW.source_id); END; CREATE TRIGGER group_delete AFTER DELETE ON collection_source_pages BEGIN INSERT INTO group_writes VALUES(OLD.source_id); END;").unwrap();
    app.rebuild_index().unwrap();
    let writes: i64 = audit
        .query_row("SELECT COUNT(*) FROM group_writes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(writes, 0);
    fs::write(&first_path, "Maya at Bay #fieldwork.").unwrap();
    app.import_source(&first_path, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let unrelated: i64 = audit
        .query_row(
            "SELECT COUNT(*) FROM group_writes WHERE source_id=?1",
            [&second.info.source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unrelated, 0);
    let affected: i64 = audit
        .query_row(
            "SELECT COUNT(*) FROM group_writes WHERE source_id=?1",
            [&first.info.source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(affected > 0);
}

#[test]
fn incremental_text_import_matches_cold_group_graph_and_search_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("collection");
    let mut app = Application::open(&root).unwrap();
    let query = || knowledge_garden::application::PageSearchRequest {
        query: "violet".into(),
        ..Default::default()
    };
    for n in 0..5 {
        let file = temp.path().join(format!("garden-{n}.txt"));
        fs::write(&file, format!("A violet at station {n}")).unwrap();
        app.import_source(&file, AcquisitionMethod::Picker).unwrap();
    }
    let before = app.collection_groups(Default::default()).unwrap();
    let graph = app.path_graph_revision().unwrap();
    let pages = app.search_pages(query()).unwrap().pages;
    assert_eq!(pages.len(), 5);
    drop(app);
    fs::remove_dir_all(root.join(".derived")).unwrap();
    let mut app = Application::open(&root).unwrap();
    assert_eq!(graph, app.path_graph_revision().unwrap());
    assert_eq!(
        before.revision,
        app.collection_groups(Default::default()).unwrap().revision
    );
    assert_eq!(
        serde_json::to_value(pages).unwrap(),
        serde_json::to_value(app.search_pages(query()).unwrap().pages).unwrap()
    );
}

#[test]
fn initial_text_claim_and_publication_leave_unrelated_index_rows_in_place() {
    use knowledge_garden::application::PageSearchRequest;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("collection");
    let mut app = Application::open_with_semantic_provider(&root, Arc::new(Topics)).unwrap();
    let input = temp.path().join("first.txt");
    fs::write(&input, "Maya at Riverside #water.").unwrap();
    app.import_source(&input, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let audit = rusqlite::Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
    audit
        .execute_batch(
            "CREATE TRIGGER retained_sources BEFORE DELETE ON sources BEGIN
             SELECT RAISE(ABORT, 'deleted an unrelated source');
         END;
         CREATE TRIGGER retained_pages BEFORE DELETE ON knowledge_pages BEGIN
             SELECT RAISE(ABORT, 'deleted an unrelated page');
         END;",
        )
        .unwrap();
    let second = temp.path().join("second.txt");
    fs::write(&second, "Maya at Bay #fieldwork.").unwrap();
    let source = app
        .import_source(&second, AcquisitionMethod::Picker)
        .unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().pop().unwrap();
    let results = app
        .search_pages(PageSearchRequest {
            processing_status: Some("processing".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(results.pages.len(), 1);
    assert_eq!(results.pages[0].source_id, source.info.source_id);
    let result = Topics.form_knowledge(&job.source_text);
    app.finish_semantic_job(job, result).unwrap();
    let inspect = |app: &mut Application| {
        let tagged = app
            .search_pages(PageSearchRequest {
                tags: vec!["fieldwork".into()],
                processing_status: Some("complete".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(tagged.pages.len(), 1);
        assert_eq!(tagged.pages[0].source_id, source.info.source_id);
        serde_json::json!({
            "tagged": tagged,
            "graph": app.path_graph_revision().unwrap(),
            "groups": app.collection_groups(Default::default()).unwrap()
        })
    };
    let before = inspect(&mut app);
    drop(audit);
    drop(app);
    fs::remove_dir_all(root.join(".derived")).unwrap();
    let after = inspect(&mut Application::open(&root).unwrap());
    assert_eq!(before, after);
}

#[test]
fn offline_initial_text_preserves_search_rows_and_rebuilds_to_the_same_status() {
    use knowledge_garden::{application::PageSearchRequest, semantic::ProviderAvailability};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("collection");
    let mut app = Application::open_with_semantic_provider(&root, Arc::new(Topics)).unwrap();
    let input = temp.path().join("pending.txt");
    fs::write(&input, "Maya at Riverside #water.").unwrap();
    let source = app
        .import_source(&input, AcquisitionMethod::Picker)
        .unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().pop().unwrap();
    let audit = rusqlite::Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
    audit
        .execute_batch(
            "CREATE TRIGGER no_rebuild BEFORE DELETE ON sources BEGIN
        SELECT RAISE(ABORT, 'an offline retry rebuilt the collection');
    END;",
        )
        .unwrap();
    app.finish_semantic_job(
        job,
        Err(ProviderError::unavailable(
            "offline".into(),
            ProviderAvailability::Network,
        )),
    )
    .unwrap();
    let inspect = |app: &mut Application| {
        let results = app
            .search_pages(PageSearchRequest {
                processing_status: Some("pending".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(results.pages.len(), 1);
        assert_eq!(results.pages[0].source_id, source.info.source_id);
        serde_json::json!({"results":results,"revision":app.path_graph_revision().unwrap()})
    };
    let before = inspect(&mut app);
    drop(audit);
    drop(app);
    fs::remove_dir_all(root.join(".derived")).unwrap();
    assert_eq!(before, inspect(&mut Application::open(&root).unwrap()));
}

#[test]
fn reading_one_indexed_page_verifies_its_own_baseline_independently() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("collection");
    let mut app = Application::open_with_semantic_provider(&root, Arc::new(Topics)).unwrap();
    let input = temp.path().join("fixture.txt");
    fs::write(&input, "Maya at Riverside #water.").unwrap();
    let source = app
        .import_source(&input, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_semantic_jobs().unwrap();
    let pages = app
        .open_source(&source.info.source_id)
        .unwrap()
        .knowledge_pages;
    assert_eq!(pages.len(), 2);
    let expected = app.open_knowledge_page(&pages[0].page_id).unwrap();
    let records = root.join(".recovery/trusted-pages/records");
    let record = records.join(hex::encode(Sha256::digest(pages[1].path.as_bytes())));
    assert!(record.is_file());
    fs::write(&record, "invalid trusted record").unwrap();
    assert_eq!(
        app.open_knowledge_page(&pages[0].page_id).unwrap().markdown,
        expected.markdown
    );
    assert!(app.open_knowledge_page(&pages[1].page_id).is_err());
    assert!(app.open_knowledge_page("page-../../unrelated").is_err());
}
