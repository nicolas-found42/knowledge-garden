#[path = "fixtures/recovery/mod.rs"]
mod recovery;
use knowledge_garden::{
    application::{AcquisitionMethod, Application, PageSearchRequest},
    extraction::LocalExtractor,
    media::{
        AudioInfo, AudioProcessor, TranscriptSegment, TranscriptionBatch, WhisperAudioProcessor,
    },
    providers::{JevSemanticProvider, SystemOneTransport},
    semantic::{
        EntityDraft, EvidenceDraft, FactDraft, KnowledgeDraft, ProviderError, SemanticProvider,
        SourceUpdateDraft, SourceUpdateRole,
    },
};
use serde_json::{json, Value};
use sha2::Digest;
use std::{
    fs,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::tempdir;

static LOCAL_ASR_TEST_LOCK: Mutex<()> = Mutex::new(());

const SPEECH_ACT_TRANSCRIPT: &str = "Observation V71. Question: should we inspect Riverside today? Decision: postpone the visit until tomorrow. Reasoning: the east bridge is flooded.";
const SPEECH_ACT_NO_EVENT_TRANSCRIPT: &str = "Question: should we inspect the bridge today? Decision: postpone the visit until tomorrow. Reasoning: water is rising.";

struct SpeechActAudio {
    transcript: &'static str,
}

struct HeldoutFixtureAudio;
impl AudioProcessor for HeldoutFixtureAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms: 19_497,
            sample_rate: 22_050.0,
            channels: 1,
            codec: "PCM signed 16-bit".into(),
        })
    }

    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }

    fn transcribe_segment(
        &self,
        _path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        assert_eq!(start_ms, 0);
        Ok(TranscriptionBatch {
            schema: 1,
            requested_start_ms: start_ms,
            requested_duration_ms: duration_ms,
            processed_duration_ms: 19_497,
            media_duration_ms: 19_497,
            state: "complete".into(),
            coverage: "frozen fixture labels".into(),
            detail: "Deterministic transcript fixture aligned to the retained WAV labels.".into(),
            segments: vec![
                TranscriptSegment {
                    segment_id: String::new(),
                    start_ms: 0,
                    end_ms: 2_923,
                    text: "Question: should we close the north gate before noon?".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                },
                TranscriptSegment {
                    segment_id: String::new(),
                    start_ms: 2_923,
                    end_ms: 6_318,
                    text: "I think we should leave it open until the inspection is complete.".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                },
                TranscriptSegment {
                    segment_id: String::new(),
                    start_ms: 7_918,
                    end_ms: 11_964,
                    text: "Decision: postpone closing the north gate until after the inspection.".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                },
                TranscriptSegment {
                    segment_id: String::new(),
                    start_ms: 11_964,
                    end_ms: 14_811,
                    text: "Reasoning: the west approach may still be icy.".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                },
                TranscriptSegment {
                    segment_id: String::new(),
                    start_ms: 14_811,
                    end_ms: 19_497,
                    text: "I might have said the west approach was clear, but I'm not sure; it could still be icy.".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                },
            ],
        })
    }
}

struct ForgedAudioSpeaker;
impl SemanticProvider for ForgedAudioSpeaker {
    fn form_knowledge(&self, source_text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = "Question: should we close the north gate before noon?";
        let byte_start = source_text.find(quote).ok_or_else(|| {
            ProviderError::recoverable("fixture transcript quote is missing".into())
        })?;
        let evidence = |source_location: Option<&str>| EvidenceDraft {
            quote: quote.into(),
            byte_start,
            byte_end: byte_start + quote.len(),
            origin: "transcribed speech".into(),
            qualifier: None,
            offset_basis: Some("audio_transcript".into()),
            source_location: source_location.map(str::to_owned),
        };
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "audio_speaker".into(),
                label: "Mara Chen".into(),
                evidence: evidence(Some("AUDIO 0–2923 ms")),
            }],
            ..KnowledgeDraft::default()
        })
    }
}

struct OutOfRangeAudioLocator;
impl SemanticProvider for OutOfRangeAudioLocator {
    fn form_knowledge(&self, source_text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = "Question: should we close the north gate before noon?";
        let byte_start = source_text.find(quote).ok_or_else(|| {
            ProviderError::recoverable("fixture transcript quote is missing".into())
        })?;
        let evidence = || EvidenceDraft {
            quote: quote.into(),
            byte_start,
            byte_end: byte_start + quote.len(),
            origin: "transcribed speech".into(),
            qualifier: None,
            offset_basis: Some("audio_transcript".into()),
            source_location: Some("AUDIO 999999–1000000 ms".into()),
        };
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "topic".into(),
                label: "North gate".into(),
                evidence: evidence(),
            }],
            facts: vec![FactDraft {
                subject: "North gate".into(),
                property: "spoken_question".into(),
                value: "Should the north gate close before noon?".into(),
                evidence: evidence(),
                record_key: None,
            }],
            ..KnowledgeDraft::default()
        })
    }
}

struct AudioLocatorMetadataProvider {
    source_location: &'static str,
}
impl SemanticProvider for AudioLocatorMetadataProvider {
    fn form_knowledge(&self, source_text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = "Question: should we close the north gate before noon?";
        let byte_start = source_text.find(quote).ok_or_else(|| {
            ProviderError::recoverable("fixture transcript quote is missing".into())
        })?;
        let evidence = EvidenceDraft {
            quote: quote.into(),
            byte_start,
            byte_end: byte_start + quote.len(),
            origin: "transcribed speech".into(),
            qualifier: None,
            offset_basis: Some("audio_transcript".into()),
            source_location: Some(self.source_location.into()),
        };
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "topic".into(),
                label: "North gate".into(),
                evidence: evidence.clone(),
            }],
            facts: vec![FactDraft {
                subject: "North gate".into(),
                property: "spoken_question".into(),
                value: "Should the north gate close before noon?".into(),
                evidence,
                record_key: None,
            }],
            ..KnowledgeDraft::default()
        })
    }
}

impl AudioProcessor for SpeechActAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms: 8_000,
            sample_rate: 48_000.0,
            channels: 1,
            codec: "synthetic labeled audio".into(),
        })
    }

    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }

    fn transcribe_segment(
        &self,
        _path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        assert_eq!(start_ms, 0);
        Ok(TranscriptionBatch {
            schema: 1,
            requested_start_ms: start_ms,
            requested_duration_ms: duration_ms,
            processed_duration_ms: 8_000,
            media_duration_ms: 8_000,
            state: "complete".into(),
            coverage: "synthetic frozen label".into(),
            detail: "Deterministic application-boundary fixture; speaker identity is unknown."
                .into(),
            segments: vec![TranscriptSegment {
                segment_id: String::new(),
                start_ms: 1_200,
                end_ms: 6_400,
                text: self.transcript.into(),
                confidence: None,
                alternatives: Vec::new(),
                speaker: None,
                speaker_state: "unidentified".into(),
                final_result: true,
            }],
        })
    }
}

struct SpeechActTransport;
impl SystemOneTransport for SpeechActTransport {
    fn complete(&self, _api_key: &str, request: &Value) -> Result<Value, ProviderError> {
        let questions = request["questions"].as_object().unwrap();
        let mut answers = serde_json::Map::new();
        for (key, question) in questions {
            let answer = match question["type"].as_str().unwrap_or_default() {
                "noul" => json!({"type":"noul","noul":0.99}),
                "choice" => {
                    let criteria = question["criteria"].as_object().unwrap();
                    let choice = match key.as_str() {
                        "source_update_role" => "unknown",
                        "source_update_evidence" => "span_0",
                        "source_order_date" | "source_order_revision" | "event_date" => "none",
                        "event_identity" => "event",
                        name if name.starts_with("person_identity_") => "uncertain",
                        name if name.starts_with("relation_") => {
                            if criteria.contains_key("location") {
                                "location"
                            } else {
                                "none"
                            }
                        }
                        name if name.starts_with("audio_speech_act_") => {
                            let instructions =
                                question["instructions"].as_str().unwrap_or_default();
                            if instructions.contains("Exact transcript span: Question:") {
                                "question"
                            } else if instructions.contains("Exact transcript span: Decision:") {
                                "decision"
                            } else if instructions.contains("Exact transcript span: Reasoning:") {
                                "reasoning"
                            } else {
                                "not_speech_act"
                            }
                        }
                        _ => criteria.keys().next().map(String::as_str).unwrap_or("none"),
                    };
                    if !criteria.contains_key(choice) {
                        return Err(ProviderError::recoverable(format!(
                            "frozen speech fixture has no option `{choice}` for `{key}`"
                        )));
                    }
                    json!({"type":"choice","choice":choice,"probabilities":{choice:0.99}})
                }
                _ => {
                    return Err(ProviderError::recoverable(
                        "Unexpected Jev question type.".into(),
                    ))
                }
            };
            answers.insert(key.clone(), answer);
        }
        Ok(json!({"model":"typesafe/jev-1.13-frozen-speech-fixture","answers":answers}))
    }
}

struct OneUncertainSpeechActTransport;
impl SystemOneTransport for OneUncertainSpeechActTransport {
    fn complete(&self, api_key: &str, request: &Value) -> Result<Value, ProviderError> {
        let mut response = <SpeechActTransport as SystemOneTransport>::complete(
            &SpeechActTransport,
            api_key,
            request,
        )?;
        if let Some(answer) = response
            .get_mut("answers")
            .and_then(Value::as_object_mut)
            .and_then(|answers| answers.get_mut("audio_speech_act_0"))
        {
            answer["probabilities"] = json!({
                "question": 0.55,
                "decision": 0.25,
                "reasoning": 0.10,
                "not_speech_act": 0.10
            });
        }
        Ok(response)
    }
}

struct InvalidSpeechActAnswerTransport {
    defect: &'static str,
}
impl SystemOneTransport for InvalidSpeechActAnswerTransport {
    fn complete(&self, api_key: &str, request: &Value) -> Result<Value, ProviderError> {
        let mut response = <SpeechActTransport as SystemOneTransport>::complete(
            &SpeechActTransport,
            api_key,
            request,
        )?;
        if let Some(answers) = response.get_mut("answers").and_then(Value::as_object_mut) {
            match self.defect {
                "missing_answer" => {
                    answers.remove("audio_speech_act_0");
                }
                "invalid_probability" => {
                    if let Some(answer) = answers.get_mut("audio_speech_act_0") {
                        answer["probabilities"]["question"] = json!("not a probability");
                    }
                }
                "unsupported_choice" => {
                    if let Some(answer) = answers.get_mut("audio_speech_act_0") {
                        answer["choice"] = json!("event_occurred");
                    }
                }
                _ => unreachable!("the test supplies a fixed malformed-response variant"),
            }
        }
        Ok(response)
    }
}

struct EmptyProvider;
impl SemanticProvider for EmptyProvider {
    fn form_knowledge(&self, _text: &str) -> Result<KnowledgeDraft, ProviderError> {
        Ok(KnowledgeDraft::default())
    }
}

struct VersionedAudioProvider;
impl SemanticProvider for VersionedAudioProvider {
    fn form_knowledge(&self, text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = if text.contains("new recording words") {
            "new recording words"
        } else {
            "old recording words"
        };
        let start = text.find(quote).unwrap();
        let evidence = EvidenceDraft {
            quote: quote.into(),
            byte_start: start,
            byte_end: start + quote.len(),
            origin: "transcribed speech".into(),
            qualifier: None,
            offset_basis: None,
            source_location: None,
        };
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "recording".into(),
                label: "visit recording".into(),
                evidence: evidence.clone(),
            }],
            facts: vec![FactDraft {
                subject: "visit recording".into(),
                property: "spoken words".into(),
                value: quote.into(),
                evidence: evidence.clone(),
                record_key: None,
            }],
            source_update: Some(SourceUpdateDraft {
                role: SourceUpdateRole::CompleteReplacement,
                evidence,
                certainty: 1.0,
                source_date: None,
                source_date_evidence: None,
                source_date_certainty: 0.0,
                source_revision: None,
                source_revision_evidence: None,
                source_revision_certainty: 0.0,
            }),
            ..KnowledgeDraft::default()
        })
    }
}

struct FixedAudio;
impl AudioProcessor for FixedAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "m4a".into(),
            duration_ms: 65_000,
            sample_rate: 48_000.0,
            channels: 2,
            codec: "AAC".into(),
        })
    }
    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }
    fn transcribe_segment(
        &self,
        _path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        assert!(duration_ms <= 30_000);
        let text = if start_ms == 0 {
            "The first fixture phrase."
        } else {
            "The later fixture phrase."
        };
        Ok(TranscriptionBatch {
            schema: 1,
            requested_start_ms: start_ms,
            requested_duration_ms: duration_ms,
            processed_duration_ms: duration_ms,
            media_duration_ms: 65_000,
            state: "complete".into(),
            coverage: "partial".into(),
            detail: "Synthetic public-boundary result; speaker unknown.".into(),
            segments: vec![TranscriptSegment {
                segment_id: String::new(),
                start_ms: start_ms + 1_000,
                end_ms: start_ms + 2_000,
                text: text.into(),
                confidence: Some(0.51),
                alternatives: vec!["An alternative phrase.".into()],
                speaker: None,
                speaker_state: "unidentified".into(),
                final_result: true,
            }],
        })
    }
}

struct VersionedAudio {
    transcribed_assets: Arc<Mutex<Vec<Vec<u8>>>>,
}

struct SilentReplacementAudio;
impl AudioProcessor for SilentReplacementAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms: 1_000,
            sample_rate: 48_000.0,
            channels: 1,
            codec: "test audio fixture".into(),
        })
    }
    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }
    fn transcribe_segment(
        &self,
        path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        let candidate = fs::read(path).map_err(|error| error.to_string())? == b"silent replacement";
        Ok(TranscriptionBatch {
            schema: 1,
            requested_start_ms: start_ms,
            requested_duration_ms: duration_ms,
            processed_duration_ms: duration_ms,
            media_duration_ms: 1_000,
            state: "complete".into(),
            coverage: "partial".into(),
            detail: "Synthetic original-bound no-recognized-speech result.".into(),
            segments: if candidate {
                Vec::new()
            } else {
                vec![TranscriptSegment {
                    segment_id: String::new(),
                    start_ms,
                    end_ms: start_ms + duration_ms,
                    text: "old recording words".into(),
                    confidence: None,
                    alternatives: Vec::new(),
                    speaker: None,
                    speaker_state: "unidentified".into(),
                    final_result: true,
                }]
            },
        })
    }
}

struct FailingAudio;
impl AudioProcessor for FailingAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms: 1_000,
            sample_rate: 48_000.0,
            channels: 1,
            codec: "test audio fixture".into(),
        })
    }
    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }
    fn transcribe_segment(
        &self,
        _path: &Path,
        _start_ms: u64,
        _duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        Err("deterministic fixture failure".into())
    }
}

struct InterruptedAudio;
impl AudioProcessor for InterruptedAudio {
    fn inspect(&self, _path: &Path) -> Result<AudioInfo, String> {
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms: 1_000,
            sample_rate: 48_000.0,
            channels: 1,
            codec: "test audio fixture".into(),
        })
    }
    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }
    fn transcribe_segment(
        &self,
        _path: &Path,
        _start_ms: u64,
        _duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        panic!("fixture process interruption")
    }
}

impl AudioProcessor for VersionedAudio {
    fn inspect(&self, path: &Path) -> Result<AudioInfo, String> {
        let bytes = fs::read(path).map_err(|error| error.to_string())?;
        let duration_ms = if bytes == b"new waveform" {
            2_000
        } else {
            1_000
        };
        Ok(AudioInfo {
            format: "wav".into(),
            duration_ms,
            sample_rate: 48_000.0,
            channels: 1,
            codec: "test audio fixture".into(),
        })
    }

    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }

    fn transcribe_segment(
        &self,
        path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        let bytes = fs::read(path).map_err(|error| error.to_string())?;
        self.transcribed_assets.lock().unwrap().push(bytes.clone());
        let media_duration_ms = if bytes == b"new waveform" {
            2_000
        } else {
            1_000
        };
        Ok(TranscriptionBatch {
            schema: 1,
            requested_start_ms: start_ms,
            requested_duration_ms: duration_ms,
            processed_duration_ms: duration_ms,
            media_duration_ms,
            state: "complete".into(),
            coverage: "partial".into(),
            detail: "Synthetic version-binding fixture.".into(),
            segments: vec![TranscriptSegment {
                segment_id: String::new(),
                start_ms,
                end_ms: start_ms + duration_ms,
                text: if bytes == b"new waveform" {
                    "new recording words".into()
                } else {
                    "old recording words".into()
                },
                confidence: None,
                alternatives: Vec::new(),
                speaker: None,
                speaker_state: "unidentified".into(),
                final_result: true,
            }],
        })
    }
}

fn app(root: &Path) -> Application {
    Application::open_with_all_providers(
        root,
        Arc::new(EmptyProvider),
        Arc::new(LocalExtractor),
        Arc::new(FixedAudio),
    )
    .unwrap()
}

#[test]
fn imports_original_then_processes_bounded_resumable_audio_with_stable_passages() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.m4a");
    let bytes = b"synthetic retained audio asset";
    fs::write(&source, bytes).unwrap();
    let collection = workspace.path().join("collection");
    let mut collection_app = app(&collection);

    let imported = collection_app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert!(imported.info.audio_processing.as_ref().unwrap().state == "pending");
    assert!(imported.body.contains("Play retained original"));
    assert!(imported.body.contains("Speaker identity is unavailable"));
    assert_eq!(
        fs::read(
            collection_app
                .original_path(&imported.info.source_id)
                .unwrap()
        )
        .unwrap(),
        bytes
    );

    collection_app.resume_due_audio_jobs().unwrap();
    let first = collection_app
        .open_source(&imported.info.source_id)
        .unwrap();
    assert_eq!(
        first.info.audio_processing.as_ref().unwrap().next_start_ms,
        30_000
    );
    assert_eq!(
        first.info.audio_processing.as_ref().unwrap().segments.len(),
        1
    );
    let stable_first_id = first.info.audio_processing.as_ref().unwrap().segments[0]
        .segment_id
        .clone();

    // Model a process loss after the segment claim was persisted but before a result was
    // accepted. Startup must retry the same window; the segment ID and knowledge stay stable.
    let path = collection_app.page_path(&imported.info.source_id).unwrap();
    let markdown = fs::read_to_string(&path).unwrap();
    assert!(markdown.contains("state: pending"));
    fs::write(
        &path,
        markdown.replace("state: pending", "state: processing"),
    )
    .unwrap();
    drop(collection_app);
    let mut restarted = app(&collection);
    let recovered = restarted.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        recovered.info.audio_processing.as_ref().unwrap().state,
        "pending"
    );
    assert_eq!(
        recovered
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .next_start_ms,
        30_000
    );
    restarted.resume_due_audio_jobs().unwrap();
    let repeated = restarted.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        repeated
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .segments
            .len(),
        2
    );
    assert_eq!(
        repeated.info.audio_processing.as_ref().unwrap().segments[0].segment_id,
        stable_first_id
    );

    restarted.resume_due_audio_jobs().unwrap();
    let second = restarted.open_source(&imported.info.source_id).unwrap();
    let audio = second.info.audio_processing.as_ref().unwrap();
    assert_eq!(audio.state, "complete", "{}", audio.detail);
    assert_eq!(audio.segments.len(), 3);
    assert!(audio
        .segments
        .iter()
        .all(|segment| segment.speaker.is_none()));
    assert!(second.body.contains("confidence 0.51"));
    assert!(second.body.contains("audio_seek=source-"));
    let jobs = restarted.claim_due_semantic_jobs(1).unwrap();
    assert_eq!(jobs.len(), 1);
    let job = jobs.into_iter().next().unwrap();
    assert!(job
        .source_text
        .contains("[AUDIO 1000–2000 ms confidence=0.51 speaker=unidentified]"));
    let quote = "The first fixture phrase.";
    let offset = job.source_text.find(quote).unwrap();
    let draft = KnowledgeDraft {
        entities: vec![EntityDraft {
            kind: "document".into(),
            label: "Fixture recording".into(),
            evidence: EvidenceDraft {
                quote: quote.into(),
                byte_start: offset,
                byte_end: offset + quote.len(),
                origin: "observed".into(),
                qualifier: None,
                offset_basis: None,
                source_location: None,
            },
        }],
        facts: vec![FactDraft {
            subject: "Fixture recording".into(),
            property: "spoken passage".into(),
            value: quote.into(),
            evidence: EvidenceDraft {
                quote: quote.into(),
                byte_start: offset,
                byte_end: offset + quote.len(),
                origin: "transcribed speech".into(),
                qualifier: None,
                offset_basis: None,
                source_location: None,
            },
            record_key: None,
        }],
        ..Default::default()
    };
    restarted.finish_semantic_job(job, Ok(draft)).unwrap();
    let page_after_knowledge = restarted.open_source(&imported.info.source_id).unwrap();
    assert_eq!(page_after_knowledge.info.semantic_state, "complete");
    let knowledge_page = restarted
        .open_knowledge_page(&page_after_knowledge.info.knowledge_pages[0].page_id)
        .unwrap();
    assert!(knowledge_page
        .markdown
        .contains("Machine transcription; wording and speaker identity are unverified."));
    assert!(knowledge_page.markdown.contains("AUDIO 1000–2000 ms"));
    assert!(knowledge_page
        .markdown
        .contains("Open audio at this timestamp"));
    assert!(knowledge_page
        .markdown
        .contains("cannot guarantee precise seeking"));
    let found = restarted
        .search_pages(PageSearchRequest {
            query: "later fixture phrase".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(found
        .pages
        .iter()
        .any(|page| page.source_id == imported.info.source_id));
    assert_eq!(
        fs::read(restarted.original_path(&imported.info.source_id).unwrap()).unwrap(),
        bytes
    );
}

#[test]
fn replacement_recording_resets_transcript_and_transcribes_the_pending_original_version() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    let old_bytes = b"old waveform";
    let new_bytes = b"new waveform";
    fs::write(&source, old_bytes).unwrap();
    let collection = workspace.path().join("collection");
    let transcribed_assets = Arc::new(Mutex::new(Vec::new()));
    let processor = Arc::new(VersionedAudio {
        transcribed_assets: Arc::clone(&transcribed_assets),
    });
    let mut app = Application::open_with_all_providers(
        &collection,
        Arc::new(VersionedAudioProvider),
        Arc::new(LocalExtractor),
        processor,
    )
    .unwrap();

    let first = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let first_job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let first_draft = VersionedAudioProvider.form_knowledge(&first_job.source_text);
    app.finish_semantic_job(first_job, first_draft).unwrap();
    assert_eq!(
        app.open_source(&first.info.source_id)
            .unwrap()
            .info
            .current_version_id
            .as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert_eq!(
        app.open_source(&first.info.source_id)
            .unwrap()
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .state,
        "complete"
    );

    let first_page = app.open_source(&first.info.source_id).unwrap();
    assert!(first_page
        .body
        .contains(&first_page.info.knowledge_pages[0].path));
    assert_eq!(
        fs::read(
            app.original_version_path(&first.info.source_id, &first.info.sha256, "original.wav")
                .unwrap()
        )
        .unwrap(),
        old_bytes
    );
    let first_audio_link = format!(
        "?audio_seek={}&at_ms=0&version={}&asset=original.wav",
        first.info.source_id, first.info.sha256
    );
    assert!(first_page.body.contains(&first_audio_link));
    let first_knowledge = app
        .open_knowledge_page(&first_page.info.knowledge_pages[0].page_id)
        .unwrap();
    assert!(first_knowledge.markdown.contains(&first_audio_link));

    fs::write(&source, new_bytes).unwrap();
    let replacement = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(replacement.info.source_id, first.info.source_id);
    let replacement_version_id = hex::encode(sha2::Sha256::digest(new_bytes));
    let prior_audio = replacement.info.audio_processing.as_ref().unwrap();
    assert_eq!(prior_audio.state, "complete");
    assert_eq!(
        prior_audio.source_version_id.as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert!(prior_audio.segments[0].text.contains("old recording words"));
    let audio = replacement.info.pending_audio_processing.as_ref().unwrap();
    assert_eq!(audio.state, "pending");
    assert_eq!(audio.duration_ms, 2_000);
    assert_eq!(audio.next_start_ms, 0);
    assert!(audio.segments.is_empty());
    assert_eq!(
        audio.source_version_id.as_deref(),
        Some(replacement_version_id.as_str())
    );
    assert_eq!(
        replacement.info.pending_version_id.as_deref(),
        Some(replacement_version_id.as_str())
    );
    assert_eq!(
        replacement.info.current_version_id.as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert_eq!(
        fs::read(app.original_path(&first.info.source_id).unwrap()).unwrap(),
        old_bytes
    );
    let replacement_version = replacement
        .info
        .versions_seen
        .iter()
        .find(|version| version.source_version_id == replacement_version_id)
        .unwrap();
    assert_eq!(
        fs::read(
            app.original_version_path(
                &replacement.info.source_id,
                &replacement_version_id,
                &replacement_version.asset
            )
            .unwrap()
        )
        .unwrap(),
        new_bytes
    );

    app.resume_due_audio_jobs().unwrap();
    assert_eq!(
        transcribed_assets.lock().unwrap().as_slice(),
        &[old_bytes.to_vec(), new_bytes.to_vec()]
    );
    let after_transcription = app.open_source(&replacement.info.source_id).unwrap();
    assert_eq!(after_transcription.info.asset, first.info.asset);
    assert_eq!(replacement_version.asset, first.info.asset);
    assert!(after_transcription.body.contains(&format!(
        "[Play retained original]({})",
        after_transcription.info.asset
    )));
    assert!(after_transcription.body.contains("old recording words"));
    // Resolve the literal Markdown destination as an external reader would.
    let link = after_transcription
        .body
        .split_once("[Open this retained replacement original](")
        .unwrap()
        .1
        .split_once(')')
        .unwrap()
        .0;
    let index = app.page_path(&replacement.info.source_id).unwrap();
    assert_eq!(
        fs::read(index.parent().unwrap().join(link)).unwrap(),
        new_bytes
    );
    assert!(after_transcription
        .body
        .contains("Candidate transcript · not published"));
    assert!(after_transcription.body.contains("new recording words"));
    assert_eq!(
        after_transcription
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .segments[0]
            .text,
        "old recording words"
    );
    assert_eq!(
        after_transcription
            .info
            .pending_audio_processing
            .as_ref()
            .unwrap()
            .segments[0]
            .text,
        "new recording words"
    );
    assert_eq!(
        after_transcription.info.current_version_id.as_deref(),
        Some(first.info.sha256.as_str()),
        "the old recording remains the current version until replacement semantics publish"
    );
    let new_job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    assert_eq!(new_job.source_version_id, replacement_version_id);
    assert!(new_job.source_text.contains("new recording words"));
    let replacement_draft = VersionedAudioProvider.form_knowledge(&new_job.source_text);
    app.finish_semantic_job(new_job, replacement_draft).unwrap();
    let published = app.open_source(&replacement.info.source_id).unwrap();
    assert_eq!(
        published.info.current_version_id.as_deref(),
        Some(replacement_version_id.as_str())
    );
    assert_eq!(
        published
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .source_version_id
            .as_deref(),
        Some(replacement_version_id.as_str())
    );
    assert!(published.info.pending_audio_processing.is_none());
    assert!(published
        .body
        .contains(&published.info.knowledge_pages[0].path));
    assert!(published.body.contains("new recording words"));
    assert!(!published.body.contains("old recording words"));
    assert!(published.body.contains(&format!(
        "?audio_seek={}&at_ms=0&version={replacement_version_id}&asset={}",
        first.info.source_id, published.info.asset
    )));
    assert_eq!(
        fs::read(app.original_path(&replacement.info.source_id).unwrap()).unwrap(),
        new_bytes
    );
    assert_eq!(
        fs::read(
            app.original_version_path(
                &replacement.info.source_id,
                &first.info.sha256,
                "original.wav"
            )
            .unwrap()
        )
        .unwrap(),
        old_bytes
    );

    drop(app);
    let restarted = Application::open(&collection).unwrap();
    // A previously displayed passage must still open the bytes that supported it,
    // even after replacement publication and collection restart.
    assert_eq!(
        fs::read(
            restarted
                .original_version_path(&first.info.source_id, &first.info.sha256, "original.wav")
                .unwrap()
        )
        .unwrap(),
        old_bytes
    );
}

#[test]
fn uncertain_audio_replacement_preserves_published_transcript_and_candidate_after_restart() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    fs::write(&source, b"old waveform").unwrap();
    let collection = workspace.path().join("collection");
    let mut app = Application::open_with_all_providers(
        &collection,
        Arc::new(VersionedAudioProvider),
        Arc::new(LocalExtractor),
        Arc::new(VersionedAudio {
            transcribed_assets: Arc::default(),
        }),
    )
    .unwrap();
    let first = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let draft = VersionedAudioProvider.form_knowledge(&job.source_text);
    app.finish_semantic_job(job, draft).unwrap();

    fs::write(&source, b"new waveform").unwrap();
    let candidate = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    let candidate_version = candidate.info.pending_version_id.unwrap();
    app.resume_due_audio_jobs().unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let mut draft = VersionedAudioProvider
        .form_knowledge(&job.source_text)
        .unwrap();
    draft.source_update.as_mut().unwrap().role = SourceUpdateRole::Unknown;
    app.finish_semantic_job(job, Ok(draft)).unwrap();
    drop(app);

    let restarted = Application::open(&collection).unwrap();
    let page = restarted.open_source(&first.info.source_id).unwrap();
    assert_eq!(
        page.info.current_version_id.as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert_eq!(
        page.info
            .audio_processing
            .as_ref()
            .unwrap()
            .source_version_id
            .as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert_eq!(
        page.info
            .pending_audio_processing
            .as_ref()
            .unwrap()
            .source_version_id
            .as_deref(),
        Some(candidate_version.as_str())
    );
    assert!(page.body.contains("old recording words"));
    assert!(page.body.contains("Candidate transcript · not published"));
    assert!(page.body.contains("new recording words"));
    assert!(!page.body.contains("Source text is empty"));
    assert_eq!(
        fs::read(restarted.original_path(&first.info.source_id).unwrap()).unwrap(),
        b"old waveform"
    );
}

#[test]
fn zero_recognized_replacement_stays_unpublished_with_the_prior_original_current() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    let original = b"spoken original";
    let candidate_bytes = b"silent replacement";
    fs::write(&source, original).unwrap();
    let collection = workspace.path().join("collection");
    let mut app = Application::open_with_all_providers(
        &collection,
        Arc::new(VersionedAudioProvider),
        Arc::new(LocalExtractor),
        Arc::new(SilentReplacementAudio),
    )
    .unwrap();
    let first = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let first_job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let first_draft = VersionedAudioProvider.form_knowledge(&first_job.source_text);
    app.finish_semantic_job(first_job, first_draft).unwrap();
    let current = app.open_source(&first.info.source_id).unwrap();
    assert_eq!(
        current.info.current_version_id.as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert!(current.body.contains("old recording words"));

    fs::write(&source, candidate_bytes).unwrap();
    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    let candidate_id = imported.info.pending_version_id.clone().unwrap();
    app.resume_due_audio_jobs().unwrap();

    let after = app.open_source(&first.info.source_id).unwrap();
    assert_eq!(after.info.asset, first.info.asset);
    let candidate_version = after
        .info
        .versions_seen
        .iter()
        .find(|version| version.source_version_id == candidate_id)
        .unwrap();
    assert_eq!(
        after.info.current_version_id.as_deref(),
        Some(first.info.sha256.as_str())
    );
    assert_eq!(
        after.info.pending_version_id.as_deref(),
        Some(candidate_id.as_str())
    );
    assert_eq!(
        after
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .source_version_id
            .as_deref(),
        Some(first.info.sha256.as_str())
    );
    let candidate = after.info.pending_audio_processing.as_ref().unwrap();
    assert_eq!(
        candidate.source_version_id.as_deref(),
        Some(candidate_id.as_str())
    );
    assert_eq!(candidate.state, "complete");
    assert!(candidate.segments.is_empty());
    assert!(after.body.contains("old recording words"));
    assert!(after
        .body
        .contains(&format!("[Play retained original]({})", after.info.asset)));
    assert!(after
        .body
        .contains("[Open this retained replacement original](../../sources/"));
    assert!(after.body.contains(&format!(
        "/versions/{candidate_id}/{})",
        candidate_version.asset
    )));
    assert!(after
        .body
        .contains("previously published transcript and current original remain available"));
    assert_eq!(
        fs::read(app.original_path(&first.info.source_id).unwrap()).unwrap(),
        original
    );
    assert_eq!(
        fs::read(
            app.original_version_path(
                &first.info.source_id,
                &candidate_id,
                &candidate_version.asset
            )
            .unwrap()
        )
        .unwrap(),
        candidate_bytes
    );
    assert!(
        app.claim_due_semantic_jobs(1).unwrap().is_empty(),
        "no transcript means no semantic evidence to publish"
    );
}

#[test]
fn failed_audio_attempts_stop_at_a_durable_per_version_limit_and_new_version_resets_it() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    fs::write(&source, b"first recording").unwrap();
    let collection = workspace.path().join("collection");
    let mut app = Application::open_with_all_providers(
        &collection,
        Arc::new(EmptyProvider),
        Arc::new(LocalExtractor),
        Arc::new(FailingAudio),
    )
    .unwrap();
    let first = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();

    for expected_attempt in 1..=3 {
        if expected_attempt > 1 {
            let current = app.open_source(&first.info.source_id).unwrap();
            let retry_at = current
                .info
                .audio_processing
                .as_ref()
                .unwrap()
                .retry_at_ms
                .unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            thread::sleep(Duration::from_millis(retry_at.saturating_sub(now)));
        }
        app.resume_due_audio_jobs().unwrap();
        let current = app.open_source(&first.info.source_id).unwrap();
        let audio = current.info.audio_processing.as_ref().unwrap();
        assert_eq!(audio.attempts, expected_attempt);
        assert_eq!(audio.failed_attempts, expected_attempt);
        assert_eq!(
            audio.source_version_id.as_deref(),
            Some(first.info.sha256.as_str())
        );
        assert_eq!(
            audio.state,
            if expected_attempt == 3 {
                "failed"
            } else {
                "pending"
            }
        );
    }
    app.resume_due_audio_jobs().unwrap();
    let exhausted = app.open_source(&first.info.source_id).unwrap();
    let exhausted_audio = exhausted.info.audio_processing.as_ref().unwrap();
    assert_eq!(
        exhausted_audio.attempts, 3,
        "exhausted work is not repeated"
    );
    assert_eq!(exhausted_audio.retry_at_ms, None);
    assert_eq!(
        fs::read(app.original_path(&first.info.source_id).unwrap()).unwrap(),
        b"first recording",
        "the exact original stays playable after retries are exhausted"
    );

    fs::write(&source, b"second recording").unwrap();
    let replacement = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    let new_audio = replacement.info.audio_processing.as_ref().unwrap();
    assert_ne!(new_audio.source_version_id, Some(first.info.sha256.clone()));
    assert_eq!(new_audio.attempts, 0);
    assert_eq!(new_audio.failed_attempts, 0);
    assert_eq!(new_audio.state, "pending");
    assert_eq!(
        fs::read(app.original_path(&first.info.source_id).unwrap()).unwrap(),
        b"first recording"
    );
}

#[test]
fn interrupted_audio_segments_stop_after_a_durable_per_version_restart_budget() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    let original = b"interrupted recording";
    fs::write(&source, original).unwrap();
    let collection = workspace.path().join("collection");
    let first = {
        let mut app = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(InterruptedAudio),
        )
        .unwrap();
        app.import_source(&source, AcquisitionMethod::Picker)
            .unwrap()
    };

    for expected_interruption in 1..=3 {
        let mut app = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(InterruptedAudio),
        )
        .unwrap();
        let interrupted = catch_unwind(AssertUnwindSafe(|| app.resume_due_audio_jobs()));
        assert!(
            interrupted.is_err(),
            "fixture simulates an interrupted segment"
        );
        drop(app);

        let reopened = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(InterruptedAudio),
        )
        .unwrap();
        let page = reopened.open_source(&first.info.source_id).unwrap();
        let audio = page.info.audio_processing.as_ref().unwrap();
        assert_eq!(audio.attempts, expected_interruption);
        assert_eq!(audio.processing_interruptions, expected_interruption);
        assert_eq!(
            audio.state,
            if expected_interruption == 3 {
                "failed"
            } else {
                "pending"
            }
        );
        assert_eq!(
            fs::read(reopened.original_path(&first.info.source_id).unwrap()).unwrap(),
            original
        );
    }
}

struct AudioCorrectionProvider;
impl SemanticProvider for AudioCorrectionProvider {
    fn form_knowledge(&self, text: &str) -> Result<KnowledgeDraft, ProviderError> {
        let quote = "I may have said 12, but actually the count could be 15.";
        let Some(start) = text.find(quote) else {
            return Ok(KnowledgeDraft::default());
        };
        let entity_quote = "The field report says 12 visits on May 17th, for about 10 minutes.";
        let Some(entity_start) = text.find(entity_quote) else {
            return Ok(KnowledgeDraft::default());
        };
        Ok(KnowledgeDraft {
            entities: vec![EntityDraft {
                kind: "document".into(),
                label: "field report".into(),
                evidence: EvidenceDraft {
                    quote: entity_quote.into(),
                    byte_start: entity_start,
                    byte_end: entity_start + entity_quote.len(),
                    origin: "transcribed speech".into(),
                    qualifier: None,
                    offset_basis: None,
                    source_location: None,
                },
            }],
            facts: vec![FactDraft {
                subject: "field report".into(),
                property: "possible visit count correction".into(),
                value: "could be 15".into(),
                evidence: EvidenceDraft {
                    quote: quote.into(),
                    byte_start: start,
                    byte_end: start + quote.len(),
                    origin: "transcribed speech".into(),
                    qualifier: Some(
                        "The speaker states an uncertain correction; compare the original audio."
                            .into(),
                    ),
                    offset_basis: None,
                    source_location: None,
                },
                record_key: None,
            }],
            ..Default::default()
        })
    }
}

fn whisper_app(root: &Path, assets: &Path) -> Application {
    Application::open_with_all_providers(
        root,
        Arc::new(AudioCorrectionProvider),
        Arc::new(LocalExtractor),
        Arc::new(WhisperAudioProcessor::new(assets)),
    )
    .unwrap()
}

#[test]
fn pinned_local_whisper_import_retrieval_evidence_restart_and_seek_fallback() {
    let _asr_lock = LOCAL_ASR_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let workspace = tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/frozen-two-speaker-uncertain-correction.wav");
    let original = fs::read(&source).unwrap();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/audio");
    let collection = workspace.path().join("collection");
    let mut app = whisper_app(&collection, &assets);

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
    let page_path = app.page_path(&imported.info.source_id).unwrap();
    let markdown = fs::read_to_string(&page_path).unwrap();
    assert!(markdown.contains("state: pending"));
    fs::write(
        &page_path,
        markdown.replacen("state: pending", "state: processing", 1),
    )
    .unwrap();
    drop(app);
    let mut app = whisper_app(&collection, &assets);
    let recovered = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        recovered.info.audio_processing.as_ref().unwrap().state,
        "pending"
    );
    assert_eq!(
        recovered
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .next_start_ms,
        0
    );
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    let audio = transcribed.info.audio_processing.as_ref().unwrap();
    assert_eq!(audio.state, "complete");
    assert_eq!(audio.segments.len(), 2);
    let segments = audio.segments.clone();
    assert!(segments.iter().all(|segment| segment.speaker.is_none()));
    assert!(segments.iter().all(|segment| segment.confidence.is_none()));
    assert!(segments[0].text.contains("12 visits on May 17th"));
    assert!(segments[0].text.contains("10 minutes"));
    assert!(segments[1].text.contains("may have said 12"));
    assert!(segments[1].text.contains("count could be 15"));
    assert!(segments[0].start_ms <= 250);
    assert!(segments[0].end_ms.abs_diff(4_300) <= 250);
    assert!(segments[1].start_ms.abs_diff(5_440) <= 250);
    assert!(segments[1].end_ms.abs_diff(11_393) <= 250);
    assert!(segments[0].end_ms < segments[1].start_ms);
    assert!(transcribed.body.contains(&format!(
        "No recognized speech · {}–{} ms",
        segments[0].end_ms, segments[1].start_ms
    )));
    let audio_locator = format!("AUDIO {}–{} ms", segments[1].start_ms, segments[1].end_ms);
    assert!(transcribed.body.contains("timestamps are estimates"));
    assert!(transcribed.body.contains("speakers are left unidentified"));

    let jobs = app.claim_due_semantic_jobs(1).unwrap();
    assert_eq!(jobs.len(), 1);
    let job = jobs.into_iter().next().unwrap();
    let result = AudioCorrectionProvider.form_knowledge(&job.source_text);
    app.finish_semantic_job(job, result).unwrap();
    let with_knowledge = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        with_knowledge.info.semantic_state, "complete",
        "semantic error: {:?}",
        with_knowledge.info.semantic_error
    );
    let fact_page = app
        .open_knowledge_page(&with_knowledge.info.knowledge_pages[0].page_id)
        .unwrap();
    assert!(fact_page.markdown.contains("could be 15"));
    assert!(fact_page.markdown.contains(&audio_locator));
    assert!(fact_page.markdown.contains("Open audio at this timestamp"));
    assert!(fact_page
        .markdown
        .contains("cannot guarantee precise seeking"));
    assert!(fact_page
        .markdown
        .contains("Machine transcription; wording and speaker identity are unverified."));
    let results = app
        .search_pages(PageSearchRequest {
            query: "count could be 15".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(results
        .pages
        .iter()
        .any(|page| page.page_id == fact_page.page_id));

    let stable_ids: Vec<_> = segments
        .iter()
        .map(|segment| segment.segment_id.clone())
        .collect();
    drop(app);
    let restarted = whisper_app(&collection, &assets);
    let after_restart = restarted.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        after_restart
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .segments
            .iter()
            .map(|segment| segment.segment_id.clone())
            .collect::<Vec<_>>(),
        stable_ids
    );
    assert_eq!(after_restart.info.knowledge_pages.len(), 1);
    assert_eq!(
        fs::read(restarted.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn pinned_local_whisper_accepts_aac_m4a_through_application_import() {
    let _asr_lock = LOCAL_ASR_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let workspace = tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/frozen-two-speaker-uncertain-correction.m4a");
    let original = fs::read(&source).unwrap();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/audio");
    let collection = workspace.path().join("collection");
    let mut app = whisper_app(&collection, &assets);
    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    let audio = transcribed.info.audio_processing.as_ref().unwrap();
    assert_eq!(audio.state, "complete", "{}", audio.detail);
    assert_eq!(audio.duration_ms, 11_393);
    assert_eq!(audio.segments.len(), 2);
    assert!(audio.segments[0].text.contains("12 visits on May 17th"));
    assert!(audio.segments[1].text.contains("count could be 15"));
    let found = app
        .search_pages(PageSearchRequest {
            query: "May 17th visits".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(found
        .pages
        .iter()
        .any(|page| page.source_id == imported.info.source_id));
}

#[test]
fn missing_bundled_whisper_model_keeps_audio_pending_and_original_available() {
    let workspace = tempdir().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/frozen-two-speaker-uncertain-correction.wav");
    let original = fs::read(&source).unwrap();
    let collection = workspace.path().join("collection");
    let missing_assets = workspace.path().join("missing-assets");
    let mut app = whisper_app(&collection, &missing_assets);
    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let pending = app.open_source(&imported.info.source_id).unwrap();
    let audio = pending.info.audio_processing.as_ref().unwrap();
    assert_eq!(audio.state, "pending");
    assert!(audio
        .detail
        .contains("bundled large-v3-turbo model is unavailable"));
    assert!(pending
        .body
        .contains("No transcript passages are available yet"));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn acquired_speech_questions_decisions_and_reasoning_publish_with_segment_evidence() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("spoken-observation.wav");
    let original = b"frozen synthetic recording bytes";
    fs::write(&source, original).unwrap();
    let collection = workspace.path().join("collection");
    let semantic = Arc::new(JevSemanticProvider::with_transport(
        "recorded-test-key".into(),
        Arc::new(SpeechActTransport),
    ));
    let mut app = Application::open_with_all_providers(
        &collection,
        semantic.clone(),
        Arc::new(LocalExtractor),
        Arc::new(SpeechActAudio {
            transcript: SPEECH_ACT_TRANSCRIPT,
        }),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        transcribed.info.audio_processing.as_ref().unwrap().segments[0].text,
        SPEECH_ACT_TRANSCRIPT
    );
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );

    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let draft =
        semantic.form_knowledge_with_prior(&job.source_text, job.prior_source_text.as_deref());
    app.finish_semantic_job(job, draft).unwrap();

    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        published.info.semantic_state, "complete",
        "{:?}",
        published.info.semantic_error
    );
    let event = published
        .info
        .knowledge_pages
        .iter()
        .find(|page| page.kind == "event")
        .expect("the spoken observation remains a navigable event");
    let markdown = app.open_knowledge_page(&event.page_id).unwrap().markdown;
    for (property, quote) in [
        ("spoken question", "should we inspect Riverside today?"),
        ("spoken decision", "postpone the visit until tomorrow"),
        ("spoken reasoning", "the east bridge is flooded"),
    ] {
        assert!(markdown.contains(&format!("**{property}:**")), "{markdown}");
        assert!(markdown.contains(quote), "{markdown}");
    }
    assert!(markdown.contains("AUDIO 1200–6400 ms"), "{markdown}");
    assert!(
        markdown.contains("Open audio at this timestamp"),
        "{markdown}"
    );
    assert!(
        markdown.contains("Machine transcription; wording and speaker identity are unverified"),
        "{markdown}"
    );
    assert!(published.body.contains("speakers are left unidentified"));
}

#[test]
fn speech_acts_without_event_identity_link_to_a_recording_anchor_not_an_invented_event() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("ordinary-speech.wav");
    let original = b"ordinary speech without an event identifier";
    fs::write(&source, original).unwrap();
    let semantic = Arc::new(JevSemanticProvider::with_transport(
        "recorded-test-key".into(),
        Arc::new(SpeechActTransport),
    ));
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        semantic.clone(),
        Arc::new(LocalExtractor),
        Arc::new(SpeechActAudio {
            transcript: SPEECH_ACT_NO_EVENT_TRANSCRIPT,
        }),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let draft =
        semantic.form_knowledge_with_prior(&job.source_text, job.prior_source_text.as_deref());
    app.finish_semantic_job(job, draft).unwrap();

    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        published.info.semantic_state, "complete",
        "speech acts without an event identifier should still be navigable: {:?}",
        published.info.semantic_error
    );
    let recording = published
        .info
        .knowledge_pages
        .iter()
        .find(|page| page.kind == "audio_recording" && page.title == "Recorded speech")
        .expect("ordinary speech has a recording-level anchor, not a fabricated event");
    let markdown = app
        .open_knowledge_page(&recording.page_id)
        .unwrap()
        .markdown;
    for (property, quote) in [
        ("spoken question", "should we inspect the bridge today?"),
        ("spoken decision", "postpone the visit until tomorrow"),
        ("spoken reasoning", "water is rising"),
    ] {
        assert!(markdown.contains(&format!("**{property}:**")), "{markdown}");
        assert!(markdown.contains(quote), "{markdown}");
    }
    assert!(markdown.contains("AUDIO 1200–6400 ms"), "{markdown}");
    assert!(published.body.contains("speakers are left unidentified"));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
    assert!(published
        .info
        .knowledge_pages
        .iter()
        .all(|page| page.kind != "event"));
}

#[test]
fn valid_low_confidence_speech_intent_stays_a_qualified_message_while_confident_neighbors_publish()
{
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("uncertain-spoken-observation.wav");
    let original = b"frozen synthetic recording bytes with one uncertain Jev intent";
    fs::write(&source, original).unwrap();
    let semantic = Arc::new(JevSemanticProvider::with_transport(
        "recorded-test-key".into(),
        Arc::new(OneUncertainSpeechActTransport),
    ));
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        semantic,
        Arc::new(LocalExtractor),
        Arc::new(SpeechActAudio {
            transcript: SPEECH_ACT_NO_EVENT_TRANSCRIPT,
        }),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    app.resume_due_semantic_jobs().unwrap();

    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        published.info.semantic_state, "complete",
        "one valid but uncertain intent should not erase its confident neighbors: {:?}",
        published.info.semantic_error
    );
    assert!(published.info.semantic_error.is_none());
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
    assert!(published.body.contains("speakers are left unidentified"));

    let uncertain = published
        .info
        .semantic_decisions
        .iter()
        .find(|decision| {
            decision
                .question
                .contains("should we inspect the bridge today?")
        })
        .expect("the low-confidence candidate and probability remain diagnosable");
    assert_eq!(uncertain.outcome, "question");
    assert_eq!(uncertain.probability, Some(0.55));
    assert!(uncertain.model.contains("frozen-speech-fixture"));

    let recording = published
        .info
        .knowledge_pages
        .iter()
        .find(|page| page.kind == "audio_recording" && page.title == "Recorded speech")
        .expect("speech without an event identifier stays on its recording anchor");
    let markdown = app
        .open_knowledge_page(&recording.page_id)
        .unwrap()
        .markdown;
    assert!(markdown.contains("**spoken message:**"), "{markdown}");
    assert!(
        markdown.contains("should we inspect the bridge today?"),
        "{markdown}"
    );
    assert!(markdown.contains("intent is uncertain"), "{markdown}");
    assert!(markdown.contains("0.55"), "{markdown}");
    assert!(!markdown.contains("**spoken question:**"), "{markdown}");
    assert!(markdown.contains("**spoken decision:**"), "{markdown}");
    assert!(markdown.contains("**spoken reasoning:**"), "{markdown}");
}

#[test]
fn malformed_speech_intent_responses_remain_pending_and_keep_the_original_after_reopen() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("malformed-spoken-observation.wav");
    let original = b"frozen synthetic recording bytes with malformed Jev answer cases";
    fs::write(&source, original).unwrap();

    for defect in [
        "missing_answer",
        "invalid_probability",
        "unsupported_choice",
    ] {
        let collection = workspace.path().join(defect);
        let semantic = Arc::new(JevSemanticProvider::with_transport(
            "recorded-test-key".into(),
            Arc::new(InvalidSpeechActAnswerTransport { defect }),
        ));
        let mut app = Application::open_with_all_providers(
            &collection,
            semantic.clone(),
            Arc::new(LocalExtractor),
            Arc::new(SpeechActAudio {
                transcript: SPEECH_ACT_NO_EVENT_TRANSCRIPT,
            }),
        )
        .unwrap();
        let imported = app
            .import_source(&source, AcquisitionMethod::Picker)
            .unwrap();
        app.resume_due_audio_jobs().unwrap();
        app.resume_due_semantic_jobs().unwrap();

        let pending = app.open_source(&imported.info.source_id).unwrap();
        assert_eq!(pending.info.semantic_state, "pending", "{defect}");
        assert!(pending.info.semantic_error.is_some(), "{defect}");
        assert!(pending.info.knowledge_pages.is_empty(), "{defect}");
        assert_eq!(
            fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
            original,
            "{defect}"
        );

        drop(app);
        let reopened = Application::open_with_all_providers(
            &collection,
            semantic,
            Arc::new(LocalExtractor),
            Arc::new(SpeechActAudio {
                transcript: SPEECH_ACT_NO_EVENT_TRANSCRIPT,
            }),
        )
        .unwrap();
        let persisted = reopened.open_source(&imported.info.source_id).unwrap();
        assert_eq!(persisted.info.semantic_state, "pending", "{defect}");
        assert!(persisted.info.semantic_error.is_some(), "{defect}");
        assert!(persisted.info.knowledge_pages.is_empty(), "{defect}");
        assert_eq!(
            fs::read(reopened.original_path(&imported.info.source_id).unwrap()).unwrap(),
            original,
            "{defect}"
        );
    }
}

#[test]
fn acquired_wav_cannot_authenticate_a_named_speaker_from_transcribed_words() {
    let workspace = tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/heldout-spoken-acts.wav");
    let original = fs::read(&source).unwrap();
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        Arc::new(ForgedAudioSpeaker),
        Arc::new(LocalExtractor),
        Arc::new(HeldoutFixtureAudio),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(imported.info.format, "wav");
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        transcribed.info.audio_processing.as_ref().unwrap().state,
        "complete"
    );
    assert!(transcribed.body.contains("speaker unidentified"));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );

    app.resume_due_semantic_jobs().unwrap();
    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(published.info.semantic_state, "pending");
    assert!(published.info.semantic_error.is_some());
    assert!(published.info.knowledge_pages.is_empty());
    assert!(published.body.contains("speaker unidentified"));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn acquired_wav_rejects_spoken_evidence_locators_beyond_the_retained_duration() {
    let workspace = tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/heldout-spoken-acts.wav");
    let original = fs::read(&source).unwrap();
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        Arc::new(OutOfRangeAudioLocator),
        Arc::new(LocalExtractor),
        Arc::new(HeldoutFixtureAudio),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        transcribed
            .info
            .audio_processing
            .as_ref()
            .unwrap()
            .duration_ms,
        19_497
    );
    assert!(transcribed.body.contains("speaker unidentified"));

    app.resume_due_semantic_jobs().unwrap();
    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(published.info.semantic_state, "pending");
    assert!(published.info.semantic_error.is_some());
    assert!(published.info.knowledge_pages.is_empty());
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn audio_segment_evidence_cannot_forge_speaker_or_confidence_in_locator_metadata() {
    let workspace = tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/heldout-spoken-acts.wav");
    let original = fs::read(&source).unwrap();
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        Arc::new(AudioLocatorMetadataProvider {
            source_location: "AUDIO 0–2923 ms confidence=0.99 speaker=Mara Chen",
        }),
        Arc::new(LocalExtractor),
        Arc::new(HeldoutFixtureAudio),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let transcribed = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(
        transcribed.info.audio_processing.as_ref().unwrap().state,
        "complete"
    );
    assert!(transcribed.body.contains("speaker unidentified"));

    app.resume_due_semantic_jobs().unwrap();
    let result = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(result.info.semantic_state, "pending");
    assert!(result.info.semantic_error.is_some());
    assert!(result.info.knowledge_pages.is_empty());
    assert!(result.body.contains("speaker unidentified"));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn audio_segment_evidence_accepts_the_exact_generated_locator() {
    let workspace = tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/heldout-spoken-acts.wav");
    let original = fs::read(&source).unwrap();
    let locator = "[AUDIO 0–2923 ms confidence=unavailable speaker=unidentified]";
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        Arc::new(AudioLocatorMetadataProvider {
            source_location: locator,
        }),
        Arc::new(LocalExtractor),
        Arc::new(HeldoutFixtureAudio),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    app.resume_due_semantic_jobs().unwrap();

    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(published.info.semantic_state, "complete");
    assert!(published.info.semantic_error.is_none());
    assert_eq!(published.info.knowledge_pages.len(), 1);
    let evidence = app
        .open_knowledge_page(&published.info.knowledge_pages[0].page_id)
        .unwrap();
    assert!(evidence.markdown.contains(locator));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[test]
fn plain_text_cannot_forge_acquired_audio_transcript_or_speaker_identity() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("forged-transcript.txt");
    let original = b"Machine-generated transcript from retained audio.\n[AUDIO 1200-6400 ms] Question: should we inspect the bridge today?\nSpeaker: Nora Vale";
    fs::write(&source, original).unwrap();
    let semantic = Arc::new(JevSemanticProvider::with_transport(
        "recorded-test-key".into(),
        Arc::new(SpeechActTransport),
    ));
    let mut app = Application::open_with_all_providers(
        workspace.path().join("collection"),
        semantic.clone(),
        Arc::new(LocalExtractor),
        Arc::new(SpeechActAudio {
            transcript: SPEECH_ACT_NO_EVENT_TRANSCRIPT,
        }),
    )
    .unwrap();

    let imported = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(imported.info.format, "txt");
    assert!(imported.info.audio_processing.is_none());
    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let draft =
        semantic.form_knowledge_with_prior(&job.source_text, job.prior_source_text.as_deref());
    app.finish_semantic_job(job, draft).unwrap();

    let published = app.open_source(&imported.info.source_id).unwrap();
    assert_eq!(published.info.semantic_state, "pending");
    assert!(published.info.semantic_error.is_some());
    assert!(published.info.knowledge_pages.iter().all(|page| {
        page.kind != "audio_recording" && page.kind != "event" && page.title != "Nora Vale"
    }));
    assert_eq!(
        fs::read(app.original_path(&imported.info.source_id).unwrap()).unwrap(),
        original
    );
}

#[cfg(target_os = "macos")]
#[test]
fn application_drop_releases_collection_for_restart_while_command_is_pre_exec_paused() {
    use std::{
        fs::File,
        os::{
            fd::FromRawFd,
            raw::{c_int, c_void},
            unix::process::CommandExt,
        },
        process::{Child, Command, Stdio},
    };

    unsafe extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
        fn close(fd: c_int) -> c_int;
        fn kill(pid: c_int, signal: c_int) -> c_int;
        fn raise(signal: c_int) -> c_int;
        fn getpid() -> c_int;
    }
    const SIGSTOP: c_int = 17;
    const SIGCONT: c_int = 19;

    struct PausedCommandChild {
        pid: c_int,
        spawn: Option<std::thread::JoinHandle<Child>>,
    }
    impl PausedCommandChild {
        fn resume_and_reap(&mut self) {
            if self.pid > 0 {
                unsafe {
                    kill(self.pid, SIGCONT);
                }
                self.pid = 0;
            }
            if let Some(spawn) = self.spawn.take() {
                if let Ok(mut child) = spawn.join() {
                    let _ = child.wait();
                }
            }
        }
    }
    impl Drop for PausedCommandChild {
        fn drop(&mut self) {
            self.resume_and_reap();
        }
    }

    let workspace = tempdir().unwrap();
    let source = workspace.path().join("retained.txt");
    let original = b"restart keeps the acquired original";
    fs::write(&source, original).unwrap();
    let collection = workspace.path().join("collection");
    let mut owner = Application::open_with_all_providers(
        &collection,
        Arc::new(EmptyProvider),
        Arc::new(LocalExtractor),
        Arc::new(InterruptedAudio),
    )
    .unwrap();
    let imported = owner
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();

    let mut output_pipe = [0; 2];
    assert_eq!(unsafe { pipe(output_pipe.as_mut_ptr()) }, 0);
    let child_stdout = unsafe { File::from_raw_fd(output_pipe[1]) };
    let parent_read = output_pipe[0];
    let spawn = std::thread::spawn(move || {
        let mut command = Command::new("/usr/bin/true");
        command.stdout(Stdio::from(child_stdout));
        unsafe {
            command.pre_exec(|| {
                let pid = getpid();
                if write(
                    1,
                    (&pid as *const c_int).cast(),
                    std::mem::size_of::<c_int>(),
                ) != std::mem::size_of::<c_int>() as isize
                {
                    return Err(std::io::Error::last_os_error());
                }
                if raise(SIGSTOP) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
        command.spawn().unwrap()
    });
    let mut child_pid = 0;
    let bytes_read = unsafe {
        read(
            parent_read,
            (&mut child_pid as *mut c_int).cast(),
            std::mem::size_of::<c_int>(),
        )
    };
    unsafe {
        close(parent_read);
    }
    let mut spawn = Some(spawn);
    if bytes_read != std::mem::size_of::<c_int>() as isize {
        if let Some(spawn) = spawn.take() {
            if let Ok(mut child) = spawn.join() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        panic!("paused subprocess did not report its PID before exec");
    }
    let mut paused_child = PausedCommandChild {
        pid: child_pid,
        spawn,
    };

    let source_id = imported.info.source_id;
    drop(owner);
    let reopened = Application::open(&collection);
    let retained_bytes = reopened
        .as_ref()
        .ok()
        .map(|app| fs::read(app.original_path(&source_id).unwrap()).unwrap());
    paused_child.resume_and_reap();

    assert!(
        reopened.is_ok(),
        "a dropped Application should permit restart while the unrelated child remains pre-exec-paused: {:?}",
        reopened.as_ref().err()
    );
    assert_eq!(retained_bytes.unwrap(), original);
}

struct InvalidAudioEnvelope {
    defect: &'static str,
}
impl AudioProcessor for InvalidAudioEnvelope {
    fn inspect(&self, path: &Path) -> Result<AudioInfo, String> {
        FixedAudio.inspect(path)
    }
    fn install_assets(&self) -> Result<(), String> {
        Ok(())
    }
    fn transcribe_segment(
        &self,
        path: &Path,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<TranscriptionBatch, String> {
        let mut batch = FixedAudio.transcribe_segment(path, start_ms, duration_ms)?;
        match self.defect {
            "unknown_schema" => batch.schema = 999,
            "failed_with_text" => batch.state = "failed".into(),
            "empty_claim_with_text" => batch.state = "no_recognized_speech".into(),
            _ => unreachable!(),
        }
        Ok(batch)
    }
}

#[test]
fn invalid_transcriber_envelopes_do_not_advance_or_publish_partial_guesswork_after_restart() {
    for defect in [
        "unknown_schema",
        "failed_with_text",
        "empty_claim_with_text",
    ] {
        let workspace = tempdir().unwrap();
        let source = workspace.path().join("recording.m4a");
        let original = b"retained invalid supporting-provider envelope fixture";
        fs::write(&source, original).unwrap();
        let collection = workspace.path().join("collection");
        let mut app = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(InvalidAudioEnvelope { defect }),
        )
        .unwrap();
        let imported = app
            .import_source(&source, AcquisitionMethod::Picker)
            .unwrap();
        app.resume_due_audio_jobs().unwrap();
        let observed = app.open_source(&imported.info.source_id).unwrap();
        let audio = observed.info.audio_processing.as_ref().unwrap();
        assert_eq!(
            audio.next_start_ms, 0,
            "{defect}: invalid result advanced coverage"
        );
        assert_eq!(audio.failed_attempts, 1, "{defect}");
        assert!(audio.segments.is_empty(), "{defect}");
        assert!(
            app.claim_due_semantic_jobs(1).unwrap().is_empty(),
            "{defect}"
        );
        drop(app);
        let reopened = Application::open(&collection).unwrap();
        let observed = reopened.open_source(&imported.info.source_id).unwrap();
        let audio = observed.info.audio_processing.as_ref().unwrap();
        assert_eq!(audio.next_start_ms, 0);
        assert_eq!(audio.state, "pending");
        assert!(audio.segments.is_empty());
        assert_eq!(
            fs::read(reopened.original_path(&imported.info.source_id).unwrap()).unwrap(),
            original
        );
    }
}

#[test]
fn real_local_acoustic_challenges_remain_qualified_searchable_and_retained_after_restart() {
    let _asr_lock = LOCAL_ASR_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/audio");
    // Source-only labels and mechanical composition were frozen before ASR on October 7.
    // These checks deliberately preserve the overlapping voice omission as a quality limit.
    for (name, query) in [
        ("accent-en-in.wav", "library"),
        ("low-noise.wav", "binder"),
        ("overlap-two-voices.wav", "delivery"),
        ("partial-final-sentence.wav", "inspection"),
    ] {
        let workspace = tempdir().unwrap();
        let collection = workspace.path().join("collection");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/audio-challenges")
            .join(name);
        let original = fs::read(&fixture).unwrap();
        let mut app = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(WhisperAudioProcessor::new(&assets)),
        )
        .unwrap();
        let imported = app
            .import_source(&fixture, AcquisitionMethod::Picker)
            .unwrap();
        app.resume_due_audio_jobs().unwrap();
        let page = app.open_source(&imported.info.source_id).unwrap();
        let audio = page.info.audio_processing.as_ref().unwrap();
        assert_eq!(audio.state, "complete", "{name}: {}", audio.detail);
        assert_eq!(audio.next_start_ms, audio.duration_ms);
        assert!(!audio.segments.is_empty(), "{name}");
        assert!(audio
            .segments
            .iter()
            .all(|segment| segment.speaker.is_none()
                && segment.confidence.is_none()
                && segment.end_ms <= audio.duration_ms
                && !segment.segment_id.is_empty()));
        for qualification in [
            "best-guess transcript",
            "Silence, overlap",
            "timestamps are estimates",
            "speakers remain unidentified",
        ] {
            assert!(page.body.contains(qualification), "{name}: {qualification}");
        }
        assert!(page.body.contains("Play retained original"));
        let coverage = page.info.extraction_coverage.as_ref().unwrap();
        assert!(coverage
            .iter()
            .all(|part| part.status != knowledge_garden::office::CoverageStatus::Complete));
        let results = app
            .search_pages(PageSearchRequest {
                query: query.into(),
                ..Default::default()
            })
            .unwrap();
        assert!(
            results
                .pages
                .iter()
                .any(|result| result.source_id == imported.info.source_id),
            "{name}"
        );
        let ids: Vec<_> = audio
            .segments
            .iter()
            .map(|segment| segment.segment_id.clone())
            .collect();
        println!("{name}: duration={} ms; transcript={:?}; coverage remains partial; speakers/confidence unknown", audio.duration_ms,
            audio.segments.iter().map(|segment| (&segment.text, segment.start_ms, segment.end_ms)).collect::<Vec<_>>());
        drop(app);
        let mut restarted = Application::open_with_all_providers(
            &collection,
            Arc::new(EmptyProvider),
            Arc::new(LocalExtractor),
            Arc::new(WhisperAudioProcessor::new(&assets)),
        )
        .unwrap();
        restarted.resume_due_audio_jobs().unwrap();
        let after = restarted.open_source(&imported.info.source_id).unwrap();
        assert_eq!(
            after
                .info
                .audio_processing
                .as_ref()
                .unwrap()
                .segments
                .iter()
                .map(|segment| segment.segment_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            fs::read(restarted.original_path(&imported.info.source_id).unwrap()).unwrap(),
            original
        );
    }
}

#[test]
fn native_undecodable_recording_keeps_exact_original_and_explicit_failed_coverage() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("damaged-recording.m4a");
    let original = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A ";
    fs::write(&source, original).unwrap();
    let collection = workspace.path().join("collection");
    let mut app = whisper_app(
        &collection,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/audio"),
    );
    let page = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    assert_eq!(
        page.info.extraction,
        knowledge_garden::application::ExtractionState::Unsupported
    );
    assert!(page.info.audio_processing.is_none());
    assert!(page
        .info
        .extraction_detail
        .contains("could not be inspected"));
    assert!(page
        .info
        .extraction_coverage
        .as_ref()
        .unwrap()
        .iter()
        .any(|part| part.status == knowledge_garden::office::CoverageStatus::Failed));
    assert!(page.body.contains("Open original"));
    assert!(app.claim_due_semantic_jobs(1).unwrap().is_empty());
    let source_id = page.info.source_id;
    drop(app);
    let reopened = Application::open(&collection).unwrap();
    assert_eq!(
        fs::read(reopened.original_path(&source_id).unwrap()).unwrap(),
        original
    );
    assert!(reopened
        .open_source(&source_id)
        .unwrap()
        .info
        .knowledge_pages
        .is_empty());
}

#[test]
fn semantic_audio_publication_recovers_external_notes_without_overriding_source() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("visit.wav");
    fs::write(&source, b"old waveform").unwrap();
    let collection = workspace.path().join("collection");
    let mut app = Application::open_with_all_providers(
        &collection,
        Arc::new(VersionedAudioProvider),
        Arc::new(LocalExtractor),
        Arc::new(VersionedAudio {
            transcribed_assets: Arc::default(),
        }),
    )
    .unwrap();
    let first = app
        .import_source(&source, AcquisitionMethod::Picker)
        .unwrap();
    app.resume_due_audio_jobs().unwrap();
    let job = app.claim_due_semantic_jobs(1).unwrap().remove(0);
    let page_path = app.page_path(&first.info.source_id).unwrap();
    let owner_note = "Owner note: preserve this recording's consent context exactly.";
    let owner_markdown = fs::read_to_string(&page_path)
        .unwrap()
        .replace("# visit\n", "# Owner's recording title\n")
        + "\n\n## Owner notes\n\n"
        + owner_note
        + "\n";
    fs::write(&page_path, &owner_markdown).unwrap();
    let draft = VersionedAudioProvider.form_knowledge(&job.source_text);
    app.finish_semantic_job(job, draft).unwrap();
    drop(app);
    let reopened = Application::open(&collection).unwrap();
    let page = reopened.open_source(&first.info.source_id).unwrap();
    assert!(!page.body.contains(owner_note));
    assert!(!page.body.contains("# Owner's recording title\n"));
    recovery::assert_retains(&collection, owner_markdown.as_bytes());
    assert!(page.body.contains("old recording words"));
    assert!(page.body.contains(&page.info.knowledge_pages[0].path));
    assert!(page.body.contains(&format!(
        "?audio_seek={}&at_ms=0&version={}&asset=original.wav",
        first.info.source_id, first.info.sha256
    )));
}
