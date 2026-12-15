import { trailPanel } from "./trails";
import { savedViewsPanel } from "./saved-views";
import { gapInspector } from "./gaps";
import {
  newComparisonView,
  comparisonSelection,
  renderComparison,
  type ComparisonViewState,
} from "./comparison";
import {
  newCollectionView,
  renderCollection,
  type CollectionViewState,
} from "./collection";
import { newQuery, renderBooleanQuery, type QueryView } from "./boolean-query";
import DOMPurify from "dompurify";
import { marked } from "marked";
import type {
  TrailStop,
  ResolvedTrailStop,
  ViewTarget,
  AcquisitionMethod,
  GardenApi,
  ExploredPath,
  ExploredPathStep,
  KnowledgePage,
  PathExploreResponse,
  PathExploreRequest,
  PathDetailsResponse,
  PathExploreDiagnostic,
  PageResult,
  PageSearchRequest,
  PageSearchResults,
  SourcePage,
  SourceSummary,
  TimelineRequest,
  TimelineResults,
} from "./api";

const LAST_NAVIGATION = "knowledge-garden:last-navigation";
const PATH_PAGE_SIZE = 50;
const PATH_WORK_BUDGET = 50;
const labels = {
  text_preserved: "Text preserved",
  empty: "No extractable text",
  structured_text: "Structured text extracted",
  partial_text: "Partially extracted",
  invalid_container: "Damaged Office container",
  encrypted: "Encrypted source",
  unsupported: "Unsupported format",
  invalid_utf8: "Text could not be decoded",
  too_large: "Text exceeds preview limit",
};

function element<K extends keyof HTMLElementTagNameMap>(tag: K, text?: string) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  return node;
}

export async function mountReader(
  root: HTMLElement,
  api: GardenApi,
): Promise<() => void> {
  const toolbar = element("header");
  toolbar.className = "toolbar";
  const brand = element("span", "Knowledge Garden");
  brand.className = "brand";
  const backButton = element("button", "Back");
  backButton.hidden = true;
  const collectionButton = element("button", "Collection");
  collectionButton.hidden = !api.collectionGroups || !api.collectionMembers;
  const searchButton = element("button", "Search");
  searchButton.dataset.focusId = "toolbar-search";
  const timelineButton = element("button", "Timeline");
  timelineButton.hidden = !api.timeline;
  const savedButton = element("button", "Saved views");
  savedButton.hidden = !api.listSavedViews || !api.openSavedView;
  const savedHost = element("aside");
  savedHost.hidden = true;
  const trailButton = element("button", "Trails");
  trailButton.dataset.focusId = "toolbar-trails";
  trailButton.hidden =
    !api.resolveTrail ||
    !api.trailSourceChoices ||
    !api.trailSelectedPassage ||
    !api.suggestTrailStops;
  const trailHost = element("aside");
  trailHost.hidden = true;
  const sourcesButton = element("button", "Sources");
  sourcesButton.setAttribute("aria-expanded", "false");
  const addButton = element("button", "Add source");
  addButton.className = "primary";
  const addRepositoryButton = element("button", "Add repository");
  const addUrlButton = element("button", "Add URL");
  const watchButton = element("button", "Watch directory");
  watchButton.hidden = !api.watchDirectory || !api.chooseDirectory;
  const setupButton = element("button", "Processing setup");
  setupButton.hidden = !api.checkLocalVisualModel || !api.checkJevConnection;
  setupButton.setAttribute("aria-expanded", "false");
  toolbar.append(
    brand,
    backButton,
    collectionButton,
    searchButton,
    timelineButton,
    savedButton,
    trailButton,
    sourcesButton,
    addButton,
    addRepositoryButton,
    addUrlButton,
    watchButton,
    setupButton,
  );
  const setup = element("section");
  setup.hidden = true;
  setup.setAttribute("aria-label", "Processing setup");
  setup.append(
    element("h2", "Processing setup"),
    element(
      "p",
      "Visual interpretation uses local Qwen qwen2.5vl:7b through Ollama. Audio transcription uses local Whisper. Model interpretations and transcripts can be wrong.",
    ),
    element(
      "p",
      "Jev typesafe/jev-1.14 assesses evidence remotely through OpenRouter. Some judgments send source excerpts or bounded projections. These checks use only built-in test data.",
    ),
    element(
      "p",
      "The current visual request limit is 8 MiB per image; Jev source-text projections are limited to 64 KiB, with questions and sometimes prior context sent separately. Source coverage and processing limits are shown with each source.",
    ),
  );
  const localCheck = element("button", "Check local model");
  const localResult = element(
    "p",
    "Local model has not been checked in this session.",
  );
  localResult.setAttribute("role", "status");
  const jevCheck = element("button", "Check Jev connection");
  const jevResult = element("p", "Jev has not been checked in this session.");
  jevResult.setAttribute("role", "status");
  setup.append(localCheck, localResult, jevCheck, jevResult);
  setupButton.addEventListener("click", () => {
    setup.hidden = !setup.hidden;
    setupButton.setAttribute("aria-expanded", String(!setup.hidden));
  });
  localCheck.addEventListener("click", async () => {
    if (!api.checkLocalVisualModel) return;
    localCheck.disabled = true;
    localResult.textContent =
      "Checking the local model. Loading it may take a moment.";
    try {
      const result = await api.checkLocalVisualModel();
      localResult.textContent = `Local model responded: ${result.model}; observed revision ${result.observed_revision}.`;
    } catch (error) {
      localResult.textContent = `Local model check failed: ${String(error)}`;
    } finally {
      localCheck.disabled = false;
    }
  });
  jevCheck.addEventListener("click", async () => {
    if (!api.checkJevConnection) return;
    jevCheck.disabled = true;
    jevResult.textContent = "Checking Jev with a synthetic example.";
    try {
      jevResult.textContent = `Jev responded: ${await api.checkJevConnection()}.`;
    } catch (error) {
      jevResult.textContent = `Jev check failed: ${String(error)}`;
    } finally {
      jevCheck.disabled = false;
    }
  });
  const urlForm = element("form");
  urlForm.className = "url-form";
  urlForm.hidden = true;
  const urlLabel = element("label", "Web address");
  const urlInput = element("input");
  urlInput.type = "url";
  urlInput.required = true;
  urlInput.autocomplete = "off";
  urlLabel.append(urlInput);
  const acquireUrl = element("button", "Retrieve this page");
  acquireUrl.type = "submit";
  const cancelUrl = element("button", "Cancel");
  cancelUrl.type = "button";
  const urlQueue = element("section");
  urlQueue.setAttribute("aria-label", "URL acquisition status");
  urlForm.append(urlLabel, acquireUrl, cancelUrl, urlQueue);
  const notice = element("p");
  notice.className = "notice";
  notice.setAttribute("role", "status");
  notice.setAttribute("aria-live", "polite");
  const sources = element("nav");
  sources.className = "sources";
  sources.setAttribute("aria-label", "Collection sources");
  sources.hidden = true;
  const comparisonTray = element("aside");
  comparisonTray.setAttribute("aria-label", "Comparison selections");
  comparisonTray.hidden = true;
  const main = element("main");
  main.className = "reader";
  const empty = element("section");
  empty.className = "empty";
  empty.append(
    element("h1", "A place for what you know"),
    element(
      "p",
      "Choose a document, recording, photo, or saved video file, or drop one anywhere in this window. Your original stays intact.",
    ),
  );
  main.append(empty);
  const collectionDiagnostics = element("details");
  collectionDiagnostics.hidden = true;
  collectionDiagnostics.setAttribute("aria-label", "External file diagnostics");
  const readingWorkspace = element("div");
  readingWorkspace.className = "reading-workspace";
  readingWorkspace.append(trailHost, main);
  root.replaceChildren(
    toolbar,
    setup,
    notice,
    comparisonTray,
    savedHost,
    collectionDiagnostics,
    urlForm,
    sources,
    readingWorkspace,
  );
  let page: SourcePage | null = null;
  let currentKnowledgePageId: string | null = null;
  let currentKnowledgeMarkdown: string | null = null;
  let currentSourceId: string | null = null;
  let currentView:
    | "empty"
    | "trail"
    | "collection"
    | "comparison"
    | "source"
    | "knowledge"
    | "search"
    | "paths"
    | "query"
    | "timeline" = "empty";
  type PathExploreUiState = {
    startPageId: string;
    startTitle: string;
    maxHops: number;
    pageSize: number;
    relationshipWorkBudget: number;
    requestCursor: string | null;
    graphRevision: string | null;
    response: PathExploreResponse | null;
    displayedPaths: ExploredPath[];
    diagnostics: PathExploreDiagnostic[];
    detailsByTarget: Record<
      string,
      {
        rawSteps: ExploredPathStep[];
        cursor: string | null;
        complete: boolean;
      }
    >;
    selectedTargetPageId: string | null;
    scrollTop: number;
    staleCursor: boolean;
  };
  let queryView: QueryView | null = null;
  let queryController: ReturnType<typeof renderBooleanQuery> | null = null;
  let currentPathExplore: PathExploreUiState | null = null;
  let pathRequestGeneration = 0;
  const pendingPathDetails = new Set<string>();
  let currentSearch: PageSearchRequest | null = null;
  let currentSelectedPageId: string | null = null;
  let currentTimeline: TimelineRequest | null = null;
  let selectedTimelineEntry: string | null = null;
  let selectedTimelineAction: "event" | "support" = "event";
  let currentCollection = newCollectionView();
  let collectionController: ReturnType<typeof renderCollection> | null = null;
  let currentComparison = newComparisonView();
  let comparisonController: ReturnType<typeof renderComparison> | null = null;
  let comparisonIntent = 0;
  let comparisonCandidate: { sourceId: string; title: string } | null = null;
  const savedPanel = savedViewsPanel(savedHost, api, openSavedView, report);
  savedButton.addEventListener("click", () => savedPanel.toggle());
  let trailNavigationIntent: number | null = null;
  let trailOrigin: NavigationState | null = null;
  let trailOriginDepth = 0;
  const trailController = trailPanel(trailHost, api, {
    current: currentTrailStop,
    source: () => (currentView === "source" ? currentSourceId : null),
    selection: () => window.getSelection()?.toString() ?? "",
    begin: () => (trailNavigationIntent = ++searchGeneration),
    cancel: () => {
      if (searchGeneration === trailNavigationIntent) ++searchGeneration;
      trailNavigationIntent = null;
    },
    active: (intent) => !disposed && intent === searchGeneration,
    origin: () => {
      const depth = navigationHistory.length;
      pushCurrentState();
      trailOrigin =
        navigationHistory.length > depth ? navigationHistory.pop()! : null;
      trailOriginDepth = depth;
      syncBackButton();
    },
    returnOrigin: async () => {
      if (!trailOrigin) return;
      ++searchGeneration;
      navigationHistory.splice(trailOriginDepth);
      await restoreNavigation(trailOrigin);
      syncBackButton();
    },
    follow: followTrailStop,
    error: report,
  });
  trailButton.addEventListener("click", () => trailController.toggle());
  function currentTrailStop(): TrailStop | null {
    let target: ViewTarget;
    if (currentView === "source" && currentSourceId)
      target = {
        source_id: currentSourceId,
        page_id: null,
        title: page?.info.title,
      };
    else if (currentView === "knowledge" && currentKnowledgePageId)
      target = {
        source_id: null,
        page_id: currentKnowledgePageId,
        title:
          main.querySelector("article")?.getAttribute("aria-label") ??
          undefined,
      };
    else return null;
    return {
      stop_id: crypto.randomUUID(),
      label: target.title ?? "Existing page",
      target,
      context: null,
    };
  }
  function showTrailOverview() {
    ++searchGeneration;
    currentView = "trail";
    currentSourceId = null;
    currentKnowledgePageId = null;
    page = null;
    const panel = element("section");
    panel.setAttribute("aria-label", "Saved trail overview");
    panel.append(
      element("h1", "Saved trail"),
      element(
        "p",
        "Choose a route stop in Trail. Each target and location is checked against current material when followed; unavailable stops retain their order.",
      ),
    );
    main.replaceChildren(panel);
    trailController.show();
    syncBackButton();
  }
  async function followTrailStop(
    resolved: ResolvedTrailStop,
    intent: number,
  ): Promise<boolean> {
    if (disposed || intent !== searchGeneration) return false;
    pushCurrentState();
    const target = resolved.stop.target;
    if (target.source_id) {
      const next = await api.openSource(target.source_id);
      if (disposed || intent !== searchGeneration) return false;
      if (
        resolved.stop.context &&
        resolved.stop.context.source_version_id !==
          (next.info.current_version_id ?? next.info.sha256)
      )
        throw new Error(
          "The source changed while this trail stop was opening. Resolve the stop again; no different location was selected.",
        );
      const published = next.info.current_version_id ?? next.info.sha256;
      if (
        next.info.versions_seen?.some(
          (v) => v.source_version_id === published && v.state === "superseded",
        )
      )
        throw new Error(
          "The trail source became superseded while opening. Choose current material; obsolete source wording was not replayed.",
        );
      showPage(next);
      if (resolved.quote) highlightQuote(resolved.quote);
      if (resolved.stop.context) {
        const context = element("section");
        context.setAttribute("aria-label", "Trail stop context");
        context.append(
          element("h2", resolved.locator ?? resolved.stop.label),
          element("p", resolved.detail),
        );
        if (resolved.quote)
          context.append(element("blockquote", resolved.quote));
        if (resolved.retained_asset) {
          const original = element(
            "button",
            resolved.stop.context.kind === "media"
              ? "Open trail recording original"
              : "Open trail supporting original",
          );
          original.addEventListener("click", () => {
            void api
              .openOriginalVersion(
                target.source_id!,
                resolved.stop.context!.source_version_id,
                resolved.retained_asset!,
              )
              .then(() => {
                if (resolved.stop.context?.kind === "media")
                  message(
                    `Opened the exact recording. Seek to ${resolved.stop.context.at_ms} ms in your media player; precise seeking is unavailable in this reader.`,
                  );
              })
              .catch(report);
          });
          context.append(original);
        }
        main.prepend(context);
      }
    } else if (target.page_id) {
      const next = await api.openKnowledgePage(target.page_id);
      if (disposed || intent !== searchGeneration) return false;
      showKnowledgePage(next);
    }
    return true;
  }
  async function openSavedView(id: string): Promise<string | null> {
    const intent = ++searchGeneration;
    const saved = await api.openSavedView!(id).catch((error) => {
      if (disposed || intent !== searchGeneration) return null;
      throw error;
    });
    if (!saved) return null;
    if (disposed || intent !== searchGeneration) return null;
    pushCurrentState();
    queryController?.stop();
    const definition = saved.definition;
    if (definition.trail) {
      trailController.replace(definition.trail);
      trailOrigin = null;
    }
    currentSearch = definition.search;
    currentTimeline = definition.timeline;
    currentCollection = newCollectionView();
    if (definition.collection) {
      const c = definition.collection;
      Object.assign(currentCollection, {
        axis: c.axis,
        query: c.query,
        draftQuery: c.query,
        presentation: c.presentation,
      });
      for (const group of saved.resolved_groups)
        currentCollection.expanded[group.group_id] = {
          group: { ...group, members: 0 },
          offset: 0,
          members: {
            items: [],
            next_offset: null,
            revision: "",
            changed: false,
          },
        };
      const selected = c.selected;
      currentCollection.selected =
        saved.resolved_references.find((r) =>
          selected?.source_id
            ? r.page_type === "source" && r.source_id === selected.source_id
            : r.page_id === selected?.page_id,
        ) ?? null;
    }
    currentComparison = newComparisonView();
    definition.comparison.forEach((v, index) => {
      const title =
        saved.resolved_references.find(
          (r) => r.page_type === "source" && r.source_id === v.source_id,
        )?.title ?? v.title;
      currentComparison.selections[index as 0 | 1] = {
        ...comparisonSelection(v.source_id, title),
        lineStart: v.line_start,
        draftLine: String(v.line_start),
      };
    });
    queryView = definition.query
      ? { ...newQuery(""), request: definition.query }
      : null;
    const paths = definition.paths;
    currentPathExplore = paths
      ? {
          startPageId: paths.start_page_id,
          startTitle:
            saved.resolved_references.find(
              (r) => r.page_id === paths.start_page_id,
            )?.title ?? paths.start_title,
          maxHops: paths.max_hops,
          pageSize: PATH_PAGE_SIZE,
          relationshipWorkBudget: PATH_WORK_BUDGET,
          requestCursor: null,
          graphRevision: null,
          response: null,
          displayedPaths: [],
          diagnostics: [],
          detailsByTarget: {},
          selectedTargetPageId: paths.selected_target_page_id,
          scrollTop: 0,
          staleCursor: false,
        }
      : null;
    updateComparisonTray();
    // Only evaluated criteria survive. Cursors, revisions and old results are never restored.
    let pending: Promise<unknown> = Promise.resolve();
    let generation = searchGeneration;
    try {
      if (definition.active === "trail") showTrailOverview();
      else if (definition.active === "search" && currentSearch)
        pending = runSearch(currentSearch, false);
      else if (definition.active === "timeline" && currentTimeline)
        pending = runTimeline(currentTimeline);
      else if (definition.active === "collection")
        pending = showCollection().ready;
      else if (definition.active === "comparison")
        pending = showComparison().ready;
      else if (definition.active === "query" && queryView) {
        showBooleanQuery(queryView);
        pending = queryController!.run();
      } else if (definition.active === "paths" && currentPathExplore)
        pending = requestPathPage(currentPathExplore, null);
      else if (definition.active === "source" && definition.target?.source_id) {
        const next = await api.openSource(definition.target.source_id);
        if (disposed || intent !== searchGeneration) return null;
        showPage(next);
      } else if (
        definition.active === "knowledge" &&
        definition.target?.page_id
      ) {
        const next = await api.openKnowledgePage(definition.target.page_id);
        if (disposed || intent !== searchGeneration) return null;
        showKnowledgePage(next);
      } else
        throw new Error(
          "The saved view's surface is unavailable. Its criteria were preserved.",
        );
      generation = searchGeneration;
      const applied = await pending;
      if (disposed || generation !== searchGeneration || applied === false)
        return null;
      message(
        saved.warnings.length
          ? saved.warnings.join(" ")
          : `Opened saved view “${saved.name}” against current knowledge.`,
      );
      return saved.name;
    } catch (error) {
      if (disposed || generation !== searchGeneration) return null;
      currentView = definition.active;
      currentSourceId = null;
      currentKnowledgePageId = null;
      currentKnowledgeMarkdown = null;
      page = null;
      const unavailable = element("section");
      unavailable.dataset.savedViewUnavailable = "true";
      unavailable.append(
        element("h1", `Saved view “${saved.name}” is unavailable`),
        element("p", String(error)),
        element(
          "p",
          saved.warnings.join(" ") ||
            "The stored criteria remain intact. Use Back to return or inspect its Markdown in Saved views.",
        ),
      );
      main.replaceChildren(unavailable);
      syncBackButton();
      throw error;
    }
  }
  type NavigationState =
    | {
        kind: "trail";
        stops: TrailStop[];
        selectedStop?: string;
        panelScroll?: number;
        scrollTop?: number;
        windowScroll?: number;
      }
    | {
        kind: "comparison";
        state: ComparisonViewState;
        scrollTop: number;
        windowScroll: number;
        focusId: string | null;
      }
    | {
        kind: "collection";
        state: CollectionViewState;
        scrollTop: number;
        windowScroll: number;
        focusId: string | null;
      }
    | { kind: "query"; state: QueryView; windowScroll: number }
    | {
        kind: "timeline";
        request: TimelineRequest;
        selectedEntry: string | null;
        selectedAction: "event" | "support";
        scrollTop: number;
        windowScroll: number;
      }
    | {
        kind: "search";
        request: PageSearchRequest;
        selectedPageId: string | null;
        scrollTop: number;
        windowScroll: number;
      }
    | {
        kind: "source";
        sourceId: string;
        scrollTop: number;
        windowScroll: number;
        focusHref: string | null;
        focusText: string | null;
        focusId: string | null;
      }
    | {
        kind: "knowledge";
        pageId: string;
        scrollTop: number;
        windowScroll: number;
        focusHref: string | null;
        focusText: string | null;
        focusId: string | null;
      }
    | {
        kind: "paths";
        state: PathExploreUiState;
        windowScroll: number;
        focusId: string | null;
      };
  const navigationHistory: NavigationState[] = [];
  let busy = false;
  let disposed = false;
  let searchGeneration = 0;
  let sourcesOffset = 0;
  let sourcesFingerprint = "";
  let refreshingSources = false;
  let sourceRefreshGeneration = 0;
  let knowledgeRefreshGeneration = 0;
  let sourceRefreshApplied = 0;
  let knowledgeRefreshApplied = 0;
  let sourcesGeneration = 0;
  let sourcesNavigationPending = false;

  function updateComparisonTray() {
    comparisonTray.hidden = currentComparison.selections.every(
      (selection) => !selection,
    );
    comparisonTray.replaceChildren(element("strong", "Comparison selections"));
    currentComparison.selections.forEach((selection, index) => {
      if (selection)
        comparisonTray.append(
          element(
            "span",
            ` ${index === 0 ? "Left" : "Right"}: ${selection.title}.`,
          ),
        );
    });
    const open = element("button", "Compare selected sources");
    open.disabled = currentComparison.selections.some(
      (selection) => !selection,
    );
    open.addEventListener("click", () => {
      if (currentView !== "comparison") pushCurrentState();
      showComparison();
    });
    const clear = element("button", "Clear comparison selections");
    clear.addEventListener("click", () => {
      ++comparisonIntent;
      currentComparison = newComparisonView();
      comparisonCandidate = null;
      updateComparisonTray();
      if (currentView === "comparison") showComparison();
    });
    comparisonTray.append(open, clear);
    if (comparisonCandidate)
      for (const index of [0, 1]) {
        const replace = element(
          "button",
          `Use ${comparisonCandidate.title} as ${index === 0 ? "left" : "right"} source`,
        );
        replace.addEventListener("click", () => {
          const candidate = comparisonCandidate!;
          currentComparison.selections[index] = comparisonSelection(
            candidate.sourceId,
            candidate.title,
          );
          comparisonCandidate = null;
          updateComparisonTray();
          pushCurrentState();
          showComparison();
        });
        comparisonTray.append(replace);
      }
  }
  function chooseComparisonSource(sourceId: string, title: string) {
    ++comparisonIntent;
    const index = currentComparison.selections.findIndex(
      (selection) => !selection,
    );
    if (index < 0) {
      comparisonCandidate = { sourceId, title };
      updateComparisonTray();
      message("Choose which comparison side to replace.");
      return;
    }
    currentComparison.selections[index] = comparisonSelection(sourceId, title);
    updateComparisonTray();
    if (currentComparison.selections.every((selection) => !!selection)) {
      pushCurrentState();
      showComparison();
      message("Two sources selected.");
    } else
      message(
        "First source selected. Read another source and select it for comparison.",
      );
  }
  function showComparison(state = currentComparison) {
    currentComparison = state;
    currentView = "comparison";
    currentSourceId = null;
    currentKnowledgePageId = null;
    ++searchGeneration;
    sources.hidden = true;
    sourcesButton.setAttribute("aria-expanded", "false");
    updateComparisonTray();
    comparisonController = renderComparison(
      main,
      api,
      currentComparison,
      (sourceId) => {
        pushCurrentState();
        const generation = ++searchGeneration;
        void api
          .openSource(sourceId)
          .then((next) => {
            if (
              !disposed &&
              currentView === "comparison" &&
              generation === searchGeneration
            )
              showPage(next);
          })
          .catch(report);
      },
      () => backButton.click(),
      report,
    );
    syncBackButton();
    return comparisonController;
  }

  function showCollection(state = currentCollection) {
    currentCollection = state;
    currentView = "collection";
    currentSourceId = null;
    currentKnowledgePageId = null;
    sources.hidden = true;
    sourcesButton.setAttribute("aria-expanded", "false");
    ++searchGeneration;
    collectionController = renderCollection(
      main,
      api,
      currentCollection,
      (item) => {
        pushCurrentState();
        const navigation = ++searchGeneration;
        const stillCurrent = () =>
          !disposed &&
          currentView === "collection" &&
          navigation === searchGeneration;
        const reveal = async () => {
          if (item.page_type === "source") {
            const next = await api.openSource(item.source_id);
            if (stillCurrent()) showPage(next);
          } else {
            const next = await api.openKnowledgePage(item.page_id);
            if (stillCurrent()) showKnowledgePage(next);
          }
        };
        void reveal().catch((error) => {
          if (stillCurrent()) report(error);
        });
      },
      report,
    );
    syncBackButton();
    return collectionController;
  }

  async function runTimeline(request: TimelineRequest) {
    if (!api.timeline) return;
    const generation = ++searchGeneration;
    const results = await api.timeline(request);
    if (disposed || generation !== searchGeneration) return;
    renderTimeline(results, request);
  }

  function renderTimeline(results: TimelineResults, request: TimelineRequest) {
    const activeFocus =
      document.activeElement instanceof HTMLElement &&
      main.contains(document.activeElement)
        ? document.activeElement.dataset.focusId
        : undefined;
    currentTimeline = { ...request, tags: [...request.tags] };
    selectedTimelineEntry = null;
    currentView = "timeline";
    currentSourceId = null;
    currentKnowledgePageId = null;
    sources.hidden = true;
    sourcesButton.setAttribute("aria-expanded", "false");
    const panel = element("section");
    panel.className = "timeline";
    panel.setAttribute("aria-label", "Timeline");
    panel.append(element("h1", "Timeline"));
    const meaningLabel = element("label", "Date meaning");
    const meaning = element("select");
    meaning.dataset.focusId = "timeline-meaning";
    meaning.setAttribute("aria-label", "Date meaning");
    for (const [value, label] of [
      ["source_event", "Source-described events"],
      ["reasoning_event", "Reasoning events"],
      ["collection_activity", "Collection activity"],
    ]) {
      const option = element("option", label);
      option.value = value;
      meaning.append(option);
    }
    meaning.value = request.date_meaning;
    meaningLabel.append(meaning);
    const orderLabel = element("label", "Sort dates");
    const order = element("select");
    order.dataset.focusId = "timeline-sort";
    order.setAttribute("aria-label", "Sort dates");
    for (const [value, label] of [
      ["ascending", "Oldest first"],
      ["descending", "Newest first"],
    ]) {
      const option = element("option", label);
      option.value = value;
      order.append(option);
    }
    order.value = request.order;
    orderLabel.append(order);
    panel.append(meaningLabel, orderLabel);
    const filters = element("form");
    const queryLabel = element("label", "Timeline words or title");
    const query = element("input");
    query.type = "search";
    query.dataset.focusId = "timeline-query";
    query.setAttribute("aria-label", "Timeline words or title");
    query.value = request.query;
    queryLabel.append(query);
    const tagsLabel = element("label", "Timeline tags");
    const tags = element("input");
    tags.dataset.focusId = "timeline-tags";
    tags.setAttribute("aria-label", "Timeline tags");
    tags.value = request.tags.join(", ");
    tagsLabel.append(tags);
    const apply = element("button", "Apply timeline filters");
    apply.type = "submit";
    apply.dataset.focusId = "timeline-apply";
    filters.append(queryLabel, tagsLabel, apply);
    panel.append(filters);
    const refresh = () =>
      void runTimeline({
        ...request,
        date_meaning: meaning.value as TimelineRequest["date_meaning"],
        order: order.value as TimelineRequest["order"],
        offset: 0,
      }).catch(report);
    meaning.addEventListener("change", refresh);
    order.addEventListener("change", refresh);
    filters.addEventListener("submit", (event) => {
      event.preventDefault();
      void runTimeline({
        ...request,
        query: query.value.trim(),
        tags: tags.value
          .split(",")
          .map((tag) => tag.trim())
          .filter(Boolean),
        offset: 0,
      }).catch(report);
    });
    const list = element("ol");
    for (const entry of results.entries) {
      const row = element("li");
      const openEvent = element("button", entry.title);
      openEvent.dataset.timelineEntry = entry.entry_id;
      openEvent.dataset.timelineAction = "event";
      openEvent.addEventListener("click", () => {
        selectedTimelineEntry = entry.entry_id;
        selectedTimelineAction = "event";
        pushCurrentState();
        const generation = ++searchGeneration;
        const action =
          entry.kind === "acquired" || entry.kind === "processed"
            ? api.openSource(entry.source_id).then((page) => {
                if (!disposed && generation === searchGeneration)
                  showPage(page);
              })
            : api.openKnowledgePage(entry.page_id).then((page) => {
                if (!disposed && generation === searchGeneration)
                  showKnowledgePage(page);
              });
        void action.catch(report);
      });
      const title = element("h2");
      title.append(openEvent);
      row.append(title);
      row.append(
        element(
          "p",
          `${entry.date_label} · ${entry.precision} · ${entry.date_status}${entry.date_start && entry.date_end ? ` · ${entry.date_start} to ${entry.date_end}` : ""}`,
        ),
      );
      if (entry.qualifier) row.append(element("p", entry.qualifier));
      if (entry.support) {
        const context = element("button", "Read timeline supporting source");
        context.dataset.timelineEntry = entry.entry_id;
        context.dataset.timelineAction = "support";
        context.addEventListener("click", () => {
          selectedTimelineEntry = entry.entry_id;
          selectedTimelineAction = "support";
          pushCurrentState();
          const generation = ++searchGeneration;
          void api
            .openSource(entry.support!.source_id)
            .then((next) => {
              if (!disposed && generation === searchGeneration) {
                showPage(next);
                const support = entry.support!;
                const currentVersion =
                  next.info.current_version_id ?? next.info.sha256;
                if (
                  support.source_version_id &&
                  support.source_version_id !== currentVersion
                ) {
                  const evidence = element("section");
                  evidence.setAttribute(
                    "aria-label",
                    "Timeline supporting evidence",
                  );
                  const notice = element(
                    "p",
                    "Timeline evidence is from an earlier retained source version; current source text may differ.",
                  );
                  notice.setAttribute("role", "status");
                  evidence.append(notice, element("blockquote", support.quote));
                  if (support.source_location)
                    evidence.append(element("p", support.source_location));
                  const version = next.info.versions_seen?.find(
                    (v) => v.source_version_id === support.source_version_id,
                  );
                  if (version?.asset) {
                    const original = element(
                      "button",
                      "Open timeline supporting original",
                    );
                    original.addEventListener(
                      "click",
                      () =>
                        void api
                          .openOriginalVersion(
                            support.source_id,
                            support.source_version_id!,
                            version.asset!,
                          )
                          .catch(report),
                    );
                    evidence.append(original);
                  } else
                    evidence.append(
                      element(
                        "p",
                        "The supporting retained original is unavailable; no different version has been substituted.",
                      ),
                    );
                  main.prepend(evidence);
                } else highlightQuote(support.quote);
              }
            })
            .catch(report);
        });
        row.append(context);
        if (entry.support.source_location)
          row.append(element("p", entry.support.source_location));
      }

      list.append(row);
    }
    if (!results.entries.length)
      panel.append(element("p", "No events match this timeline."));
    panel.append(list);
    panel.append(
      element(
        "p",
        "Approximate dates sort by interval start, then end. Unknown and conflicting dates follow dated entries in both directions; equal dates use stable entry identity. Acquisition times describe collection activity only.",
      ),
    );
    if (request.offset > 0) {
      const previous = element("button", "Previous timeline page");
      previous.addEventListener(
        "click",
        () =>
          void runTimeline({
            ...request,
            offset: Math.max(0, request.offset - 50),
          }).catch(report),
      );
      panel.append(previous);
    }
    if (results.next_offset !== null) {
      const next = element("button", "Next timeline page");
      next.addEventListener(
        "click",
        () =>
          void runTimeline({ ...request, offset: results.next_offset! }).catch(
            report,
          ),
      );
      panel.append(next);
    }
    main.replaceChildren(panel);
    if (activeFocus)
      main
        .querySelector<HTMLElement>(
          `[data-focus-id="${CSS.escape(activeFocus)}"]`,
        )
        ?.focus();
  }

  function message(text: string) {
    if (!disposed) notice.textContent = text;
  }
  function report(error: unknown) {
    message(error instanceof Error ? error.message : String(error));
  }

  async function refreshUrlQueue() {
    try {
      const items = await api.listUrlAcquisitions();
      urlQueue.replaceChildren();
      if (!items.length) return;
      urlQueue.append(element("h2", "URL acquisitions"));
      for (const item of items) {
        const row = element("p");
        const retry = item.retry_at
          ? ` Next retry: ${new Date(item.retry_at).toLocaleString()}.`
          : "";
        const previous = item.previous_source_available
          ? " Previously retained source material remains available."
          : "";
        row.textContent = `${item.url} — ${item.state}; ${item.attempts} attempt(s). ${item.last_error}${retry}${previous}`;
        urlQueue.append(row);
      }
    } catch (error) {
      report(error);
    }
  }

  function syncBackButton() {
    backButton.hidden = navigationHistory.length === 0;
    // Every view transition ends here, so this is the one place the durable
    // navigation record follows what the reader is actually showing.
    persistNavigation(captureState());
  }

  function captureState(): NavigationState | null {
    const mainArticle = main.querySelector("article");
    if (currentView === "trail") {
      return {
        kind: "trail",
        stops: trailController.stops(),
        selectedStop: trailController.selectedStop(),
        panelScroll: trailHost.scrollTop,
        scrollTop: main.scrollTop,
        windowScroll: window.scrollY,
      };
    } else if (currentView === "comparison") {
      return {
        kind: "comparison",
        state: structuredClone(currentComparison),
        scrollTop: main.scrollTop,
        windowScroll: window.scrollY,
        focusId:
          document.activeElement instanceof HTMLElement
            ? (document.activeElement.dataset.focusId ?? null)
            : null,
      };
    } else if (currentView === "collection") {
      return {
        kind: "collection",
        state: structuredClone(currentCollection),
        scrollTop: main.scrollTop,
        windowScroll: window.scrollY,
        focusId:
          document.activeElement instanceof HTMLElement
            ? (document.activeElement.dataset.focusId ?? null)
            : null,
      };
    } else if (currentView === "query" && queryView) {
      queryView.scrollTop = main.scrollTop;
      return {
        kind: "query",
        state: structuredClone(queryView),
        windowScroll: window.scrollY,
      };
    } else if (currentView === "paths" && currentPathExplore) {
      currentPathExplore.scrollTop = main.scrollTop;
      return {
        kind: "paths",
        focusId:
          document.activeElement instanceof HTMLElement
            ? (document.activeElement.dataset.focusId ?? null)
            : null,
        state: {
          ...currentPathExplore,
          displayedPaths: [...currentPathExplore.displayedPaths],
          diagnostics: [...currentPathExplore.diagnostics],
          detailsByTarget: Object.fromEntries(
            Object.entries(currentPathExplore.detailsByTarget).map(
              ([target, detail]) => [
                target,
                { ...detail, rawSteps: [...detail.rawSteps] },
              ],
            ),
          ),
        },
        windowScroll: window.scrollY,
      };
    } else if (currentView === "timeline" && currentTimeline) {
      return {
        kind: "timeline",
        request: { ...currentTimeline, tags: [...currentTimeline.tags] },
        selectedEntry: selectedTimelineEntry,
        selectedAction: selectedTimelineAction,
        scrollTop: main.scrollTop,
        windowScroll: window.scrollY,
      };
    } else if (currentView === "search" && currentSearch) {
      return {
        kind: "search",
        request: { ...currentSearch, tags: [...currentSearch.tags] },
        selectedPageId: currentSelectedPageId,
        scrollTop: main.scrollTop,
        windowScroll: window.scrollY,
      };
    } else if (currentView === "source" && currentSourceId) {
      const activeLink = document.activeElement?.closest("a");
      return {
        kind: "source",
        sourceId: currentSourceId,
        scrollTop: mainArticle?.scrollTop ?? 0,
        windowScroll: window.scrollY,
        focusHref: activeLink?.getAttribute("href") ?? null,
        focusText: activeLink?.textContent ?? null,
        focusId:
          document.activeElement instanceof HTMLElement
            ? (document.activeElement.dataset.focusId ?? null)
            : null,
      };
    } else if (currentView === "knowledge" && currentKnowledgePageId) {
      const activeLink = document.activeElement?.closest("a");
      return {
        kind: "knowledge",
        pageId: currentKnowledgePageId,
        scrollTop: mainArticle?.scrollTop ?? 0,
        windowScroll: window.scrollY,
        focusHref: activeLink?.getAttribute("href") ?? null,
        focusText: activeLink?.textContent ?? null,
        focusId:
          document.activeElement instanceof HTMLElement
            ? (document.activeElement.dataset.focusId ?? null)
            : null,
      };
    }
    return null;
  }

  // Navigation context is durable across restarts without an explicitly saved
  // view: the last page, scope, filters, selection, and scroll travel together.
  function persistNavigation(state: NavigationState | null) {
    if (disposed) return;
    try {
      if (!state) {
        localStorage.removeItem(LAST_NAVIGATION);
        return;
      }
      // Remember one nearby scope, never a chain of visited pages or a
      // snapshot of their evidence. Re-run its request on return.
      const returnTo =
        state.kind === "source" || state.kind === "knowledge"
          ? lastReturnScope()
          : undefined;
      localStorage.setItem(
        LAST_NAVIGATION,
        JSON.stringify({ ...state, returnTo }),
      );
    } catch {
      /* Reading works without browser storage. */
    }
  }

  function isReturnScope(state: NavigationState) {
    return (
      state.kind === "search" ||
      state.kind === "timeline" ||
      state.kind === "collection" ||
      state.kind === "trail"
    );
  }

  function lastReturnScope() {
    for (let i = navigationHistory.length - 1; i >= 0; --i) {
      if (isReturnScope(navigationHistory[i])) return navigationHistory[i];
    }
  }

  function readNavigation(): NavigationState | null {
    try {
      const stored = localStorage.getItem(LAST_NAVIGATION);
      if (!stored) return null;
      const { returnTo, ...state } = JSON.parse(stored) as NavigationState & {
        returnTo?: NavigationState;
      };
      if (
        (state.kind === "source" || state.kind === "knowledge") &&
        returnTo &&
        isReturnScope(returnTo)
      )
        navigationHistory.push(returnTo);
      return state;
    } catch {
      return null;
    }
  }

  function pushCurrentState() {
    const state = captureState();
    if (state) navigationHistory.push(state);
    persistNavigation(state);
    syncBackButton();
  }

  // Refreshing a page is not a navigation action. Keep open disclosures and
  // the active control, including focus outside the article.
  let refreshingArticle = false;
  function refreshArticle(render: () => void) {
    const previous = main.querySelector("article");
    const focused = document.activeElement as HTMLElement | null;
    const inside = main.contains(focused);
    const scroll = previous?.scrollTop ?? 0;
    const open = new Set(
      Array.from(
        main.querySelectorAll("details[open] > summary"),
        (node) => node.textContent,
      ),
    );
    refreshingArticle = true;
    try {
      render();
    } finally {
      refreshingArticle = false;
    }
    const article = main.querySelector("article");
    if (!article) return;
    main.querySelectorAll("details").forEach((details) => {
      if (open.has(details.querySelector("summary")?.textContent ?? ""))
        details.open = true;
    });
    article.scrollTop = scroll;
    if (inside && focused) {
      const match = Array.from(
        main.querySelectorAll<HTMLElement>(
          "button, a, summary, [data-focus-id]",
        ),
      ).find((node) =>
        focused.dataset.focusId
          ? node.dataset.focusId === focused.dataset.focusId
          : node.tagName === focused.tagName &&
            node.textContent === focused.textContent &&
            node.getAttribute("href") === focused.getAttribute("href"),
      );
      (match ?? article).focus({ preventScroll: true });
    }
  }

  function showMarkdown(
    markdown: string,
    title: string,
    sourceId: string,
    originalAsset?: string,
  ) {
    if (disposed) return;
    searchGeneration++;
    const article = element("article");
    article.tabIndex = -1;
    article.setAttribute("aria-label", title);
    article.innerHTML = DOMPurify.sanitize(
      marked.parse(markdown.replace(/^---\n[\s\S]*?\n---\n/, ""), {
        async: false,
      }),
      {
        USE_PROFILES: { html: true },
        FORBID_TAGS: ["img", "video", "audio", "iframe", "style", "form"],
        FORBID_ATTR: ["style", "id", "name"],
      },
    );
    let frameRequest = 0;
    article.addEventListener("click", (event) => {
      const link = (event.target as Element).closest("a");
      if (!link) return;
      event.preventDefault();
      const href = link.getAttribute("href") ?? "";
      const videoFrameMatch = href.match(
        /^\?video_frame=(source-[a-f0-9]{64})&at_ms=(\d+)&version=([a-f0-9]{64})&asset=(original(?:\.[a-zA-Z0-9]+)?)$/,
      );
      const containerMatch = href.match(
        /^\?container_source=(source-[a-f0-9]{64})&version=([a-f0-9]{64})&asset=(original\.(?:eml|zip))&locator=([A-Za-z0-9%]+)$/,
      );
      const audioSeekMatch = href.match(
        /^\?audio_seek=(source-[a-f0-9]{64})&at_ms=(\d+)(?:&version=([a-f0-9]{64})&asset=(original(?:\.[a-zA-Z0-9]+)?))?$/,
      );
      const knowledgeMatch = href.match(
        /(?:\.\.\/)?pages\/(page-[a-zA-Z0-9-]+)\.md/,
      );
      const sourceMatch = href.match(
        /(?:\.\.\/)?sources\/([a-f0-9]{64})\/index\.md/,
      );
      const versionedOriginalMatch = href.match(
        /^(?:\.\.\/)*sources\/([a-f0-9]{64})\/versions\/([a-f0-9]{64})\/(original(?:\.[a-zA-Z0-9]+)?)$/,
      );
      const originalMatch = href.match(
        /^(?:\.\.\/)*sources\/([a-f0-9]{64})\/(original(?:\.[a-zA-Z0-9]+)?)$/,
      );
      if (containerMatch) {
        let locator: string;
        try {
          locator = decodeURIComponent(containerMatch[4]);
        } catch {
          message("The container location is invalid.");
          return;
        }
        if (!/^(EMAIL |ZIP )/.test(locator) || !api.previewContainerPart) {
          message("The container part preview is unavailable.");
          return;
        }
        void api
          .previewContainerPart(
            containerMatch[1],
            containerMatch[2],
            containerMatch[3],
            locator,
          )
          .then((text) => {
            if (disposed || !article.isConnected) return;
            const preview = element("section");
            preview.setAttribute("aria-label", "Retained container part");
            preview.append(
              element("p", `Retained source part ${locator}`),
              element("pre", text),
            );
            link.after(preview);
          })
          .catch(report);
      } else if (videoFrameMatch) {
        const atMs = Number(videoFrameMatch[2]);
        if (!Number.isSafeInteger(atMs)) {
          message(
            "This frame timestamp is unavailable. Open the retained original instead.",
          );
          return;
        }
        if (!api.previewVideoFrame) {
          message(
            `Frame preview is unavailable. Open the retained original and seek manually to ${atMs} ms.`,
          );
          return;
        }
        const request = ++frameRequest;
        void api
          .previewVideoFrame(
            videoFrameMatch[1],
            videoFrameMatch[3],
            videoFrameMatch[4],
            atMs,
          )
          .then((preview) => {
            if (disposed || !article.isConnected || request !== frameRequest)
              return;
            if (!preview.data_url.startsWith("data:image/jpeg;base64,"))
              throw new Error("The video preview is unavailable.");
            const figure = element("figure");
            figure.dataset.videoPreview = "true";
            const image = element("img");
            image.src = preview.data_url;
            image.alt = `Retained video frame at ${preview.frame.actual_ms} ms`;
            image.style.maxWidth = "100%";
            image.style.maxHeight = "640px";
            const caption = element(
              "figcaption",
              `Requested ${atMs} ms; decoded ${preview.frame.actual_ms} ms. This bounded preview shows one moment. OCR regions use a bottom-left origin; speech, captions, and classifier predictions retain their separate qualifications.`,
            );
            caption.tabIndex = -1;
            figure.append(image, caption);
            article.querySelector("[data-video-preview]")?.remove();
            link.after(figure);
            caption.focus();
          })
          .catch((error) => {
            if (!disposed && article.isConnected && request === frameRequest)
              message(
                `Frame preview unavailable: ${String(error)}. Open the retained original and seek manually to ${atMs} ms.`,
              );
          });
      } else if (audioSeekMatch) {
        const timestampMs = Number(audioSeekMatch[2]);
        if (!Number.isSafeInteger(timestampMs)) {
          message(
            "This recording timestamp is unavailable. Open the retained original instead.",
          );
          return;
        }
        const opening = audioSeekMatch[3]
          ? api.openOriginalVersion(
              audioSeekMatch[1],
              audioSeekMatch[3],
              audioSeekMatch[4],
            )
          : api.openOriginal(audioSeekMatch[1]);
        void opening
          .then(() => {
            message(
              `Opened the retained recording. Seek to ${Math.floor(timestampMs / 60000)}:${String(Math.floor(timestampMs / 1000) % 60).padStart(2, "0")} in your ${/\.(mp4|mov|m4v)$/i.test(audioSeekMatch[4] ?? originalAsset) ? "media" : "audio"} player; precise seeking is unavailable in this reader.`,
            );
          })
          .catch(report);
      } else if (
        href === originalAsset ||
        href === `knowledge-original:${sourceId}`
      ) {
        void api.openOriginal(sourceId).catch(report);
      } else if (sourceMatch) {
        pushCurrentState();
        void api
          .openSource(`source-${sourceMatch[1]}`)
          .then(showPage)
          .catch(report);
      } else if (versionedOriginalMatch) {
        void api
          .openOriginalVersion(
            `source-${versionedOriginalMatch[1]}`,
            versionedOriginalMatch[2],
            versionedOriginalMatch[3],
          )
          .catch(report);
      } else if (originalMatch) {
        void api
          .openOriginalAsset(`source-${originalMatch[1]}`, originalMatch[2])
          .catch(report);
      } else if (
        (currentKnowledgePageId || page?.info.page_id) &&
        api.resolvePageLink &&
        /\.md(?:[?#]|$)/i.test(href) &&
        !/^[a-z]+:/i.test(href)
      ) {
        const origin = (currentKnowledgePageId ?? page?.info.page_id)!;
        void api
          .resolvePageLink(origin, href)
          .then((id) => {
            if (
              disposed ||
              (currentKnowledgePageId ?? page?.info.page_id) !== origin
            )
              return;
            pushCurrentState();
            return api.openKnowledgePage(id).then(showKnowledgePage);
          })
          .catch(report);
      } else if (knowledgeMatch) {
        pushCurrentState();
        void api
          .openKnowledgePage(knowledgeMatch[1])
          .then(showKnowledgePage)
          .catch(report);
      } else {
        message("This reference is preserved in the Markdown page.");
      }
    });
    main.replaceChildren(article);
    if (!refreshingArticle) {
      sources.hidden = true;
      sourcesButton.setAttribute("aria-expanded", "false");
      persistNavigation(captureState());
      article.focus();
    }
    return article;
  }

  function showPage(next: SourcePage) {
    if (disposed) return;
    page = next;
    currentSourceId = next.info.source_id;
    currentKnowledgePageId = null;
    currentView = "source";
    const article = showMarkdown(
      next.body,
      next.info.title,
      next.info.source_id,
      next.info.asset,
    );
    if (!article) return;
    if (api.removeSource) {
      const removal = element("details");
      removal.append(element("summary", "Remove source"));
      removal.append(
        element(
          "p",
          "Removing this source stops processing and removes its evidence. Knowledge supported only by this source will be removed. A recovery copy is kept, and the original file is not deleted.",
        ),
      );
      const confirm = element("button", "Confirm removal");
      confirm.addEventListener("click", async () => {
        confirm.disabled = true;
        try {
          await api.removeSource!(next.info.source_id);
          if (!disposed) {
            clearRemovedPage();
            sourcesFingerprint = "";
            if (!sources.hidden) await loadSources(0, false);
          }
        } catch (error) {
          confirm.disabled = false;
          report(error);
        }
      });
      removal.append(confirm);
      article.prepend(removal);
    }
    if (api.previewContainerPart && /^(eml|zip)$/.test(next.info.format)) {
      const locations = new Set(
        Array.from(
          next.body.matchAll(
            /\[((?:EMAIL (?:part=[0-9.]+|header=(?:From|To|Cc|Date|Subject))|ZIP member=[0-9]+ name=[A-Za-z0-9%]+))\]/g,
          ),
          (match) => match[1],
        ),
      );
      if (locations.size) {
        const parts = element("section");
        parts.setAttribute("aria-label", "Retained container parts");
        parts.append(element("h2", "Retained parts"));
        for (const locator of locations) {
          const button = element("button", `View ${locator}`);
          button.addEventListener("click", () => {
            void api.previewContainerPart!(
              next.info.source_id,
              next.info.sha256,
              next.info.asset,
              locator,
            )
              .then((text) => {
                if (disposed || !article.isConnected) return;
                parts.querySelector("[data-part-preview]")?.remove();
                const preview = element("section");
                preview.dataset.partPreview = "true";
                preview.setAttribute("aria-label", "Retained container part");
                preview.append(
                  element("p", `Retained source part ${locator}`),
                  element("pre", text),
                );
                parts.append(preview);
              })
              .catch(report);
          });
          parts.append(button);
        }
        article.prepend(parts);
      }
    }
    if (api.comparisonSide) {
      const compare = element("button", "Compare this source");
      compare.dataset.focusId = "compare-source";
      compare.addEventListener("click", () =>
        chooseComparisonSource(next.info.source_id, next.info.title),
      );
      article.prepend(compare);
    }

    if (
      /^(?:jpg|jpeg|png|heic|heif|tif|tiff|webp)$/.test(next.info.format) &&
      api.previewOriginal
    ) {
      const previewButton = element("button", "Show image preview");
      previewButton.addEventListener("click", async () => {
        previewButton.disabled = true;
        try {
          const url = await api.previewOriginal!(next.info.source_id);
          if (
            disposed ||
            currentSourceId !== next.info.source_id ||
            !article.isConnected
          )
            return;
          if (!url.startsWith("data:image/jpeg;base64,"))
            throw new Error("The photo preview is unavailable.");
          const image = element("img");
          image.src = url;
          image.alt = `Retained photo preview: ${next.info.title}`;
          image.style.maxWidth = "100%";
          image.style.maxHeight = "640px";
          const figure = element("figure");
          figure.append(
            image,
            element(
              "figcaption",
              "Use the OCR normalized region coordinates above with a bottom-left origin. This preview provides a whole-image fallback for evidence without a region; metadata, captions and classifier predictions retain their stated origins.",
            ),
          );
          previewButton.replaceWith(figure);
        } catch (error) {
          previewButton.disabled = false;
          report(error);
        }
      });
      article.prepend(previewButton);
    }
    if (next.info.update_status) {
      const published =
        Boolean(next.info.current_version_id) ||
        next.info.semantic_state === "complete";
      const failed =
        ["failed", "incomplete"].includes(next.info.update_status) ||
        (!published && next.info.semantic_state === "failed");
      const state = failed
        ? "failed"
        : next.info.update_status === "uncertain"
          ? "uncertain"
          : "pending";
      const label = `${published ? "Update" : "Processing"} ${state}`;
      const notice = element(
        "p",
        published
          ? `${label} · Showing the last successful version.`
          : `${label} · Available local extraction is shown; knowledge processing has not finished.`,
      );
      notice.className = "update-status";
      article.prepend(notice);
      const candidate = next.info.versions_seen?.find(
        (version) => version.source_version_id === next.info.pending_version_id,
      );
      if (candidate?.asset) {
        const openPending = element("button", "Open pending original");
        openPending.addEventListener("click", () => {
          void api
            .openOriginalVersion(
              next.info.source_id,
              candidate.source_version_id,
              candidate.asset!,
            )
            .catch(report);
        });
        notice.append(" ", openPending);
      }
    }
    const details = element("details");
    details.className = "source-info";
    details.append(element("summary", "Source information"));
    const definition = element("dl");
    const currentVersion = next.info.versions_seen?.find(
      (version) => version.source_version_id === next.info.current_version_id,
    );
    const rows = [
      ["Original", next.info.original_name],
      ["Processing", labels[next.info.extraction]],
      [
        "Knowledge",
        next.info.semantic_state === "complete"
          ? "Ready"
          : next.info.semantic_state === "unavailable"
            ? next.info.extraction === "empty"
              ? "No text to process"
              : "Not available for this format"
            : next.info.semantic_state === "failed"
              ? "Processing failed"
              : next.info.semantic_state === "processing"
                ? "Semantic processing in progress"
                : next.info.semantic_error && next.info.semantic_retry_at
                  ? "Waiting to retry semantic processing"
                  : "Waiting for semantic processing",
      ],
      [
        "Coverage",
        next.info.semantic_state === "complete"
          ? "Supported semantic spans are published with their original evidence and qualifiers."
          : next.info.extraction_detail,
      ],
      ["Format", next.info.format || "No extension"],
      ["Size", `${next.info.bytes.toLocaleString()} bytes`],
      ["Source identity", next.info.source_id],
      ["Page identity", next.info.page_id],
    ];
    if (next.info.repository) {
      rows.push(
        ["Repository", next.info.repository.repository_path],
        ["Repository identity", next.info.repository.repository_id],
        ["File in repository", next.info.repository.relative_path],
        ["Acquired file revision", `SHA-256 ${next.info.sha256}`],
        [
          "Revision basis",
          "Exact retained file content; a working-folder import does not establish a Git commit or a consistent repository-wide snapshot.",
        ],
        [
          "Code concept coverage",
          "Rust struct, enum and trait declarations with adjacent /// documentation are candidates for concept pages. Other code remains readable source text; semantic completion covers supported spans only.",
        ],
      );
    }
    if (currentVersion?.state === "superseded") {
      rows.splice(3, 0, [
        "Version status",
        "Superseded source version retained as history. Its original remains available.",
      ]);
    }
    if (next.info.semantic_error)
      rows.push(["Semantic status", next.info.semantic_error]);
    const availabilityLabels = {
      network: "Waiting for network access",
      quota: "Waiting for provider quota",
      authentication: "Waiting for provider credentials",
      model_unavailable: "Waiting for the selected model",
      capability_unavailable: "Waiting for provider capability",
    };
    if (next.info.provider_availability) {
      rows.push([
        "Remote processing",
        availabilityLabels[next.info.provider_availability],
      ]);
      if (next.info.semantic_retry_at) {
        rows.push([
          "Recovery",
          `Automatic retry scheduled: ${new Date(Number(next.info.semantic_retry_at)).toLocaleString()}. Local content and retained originals remain available.`,
        ]);
      }
    }
    for (const acquisition of next.info.acquisitions) {
      rows.push([
        "Acquired from",
        acquisition.requested_url ?? acquisition.path,
      ]);
      if (
        acquisition.final_url &&
        acquisition.final_url !== acquisition.requested_url
      )
        rows.push(["Final address", acquisition.final_url]);
      if (
        acquisition.http_status !== undefined &&
        acquisition.http_status !== null
      )
        rows.push(["HTTP status", String(acquisition.http_status)]);
      if (acquisition.content_type)
        rows.push(["Content type", acquisition.content_type]);
      rows.push([
        "Received",
        new Date(Number(acquisition.received_at)).toLocaleString(),
      ]);
      rows.push([
        "Added by",
        acquisition.method === "picker"
          ? "File picker"
          : acquisition.method === "drop"
            ? "File drop"
            : acquisition.method === "watch"
              ? "Watched directory"
              : acquisition.method === "repository"
                ? "Repository folder"
                : "URL",
      ]);
    }
    const retainedVersions = (next.info.versions_seen ?? []).filter(
      (version) =>
        version.asset &&
        version.source_version_id !== next.info.current_version_id &&
        version.source_version_id !== next.info.pending_version_id,
    );
    if (retainedVersions.length > 0) {
      const versionList = element("ul");
      for (const version of retainedVersions) {
        const item = element("li");
        const openVersion = element(
          "button",
          `Open retained original · ${version.source_version_id.slice(0, 12)}`,
        );
        openVersion.addEventListener("click", () => {
          void api
            .openOriginalVersion(
              next.info.source_id,
              version.source_version_id,
              version.asset!,
            )
            .catch(report);
        });
        item.append(openVersion);
        versionList.append(item);
      }
      const retainedOriginals = element("dd");
      retainedOriginals.append(versionList);
      definition.append(element("dt", "Retained originals"), retainedOriginals);
    }
    for (const [label, value] of rows)
      definition.append(element("dt", label), element("dd", value));
    for (const part of next.info.extraction_coverage ?? []) {
      definition.append(
        element("dt", `Coverage · ${part.scope.replaceAll("_", " ")}`),
        element(
          "dd",
          `${part.status}: ${part.detail} (${part.source_location})`,
        ),
      );
    }
    details.append(definition);
    main.append(details);
    if (api.inspectGaps)
      main.append(gapInspector(api, next.info.source_id, report));
  }

  function showKnowledgePage(next: KnowledgePage) {
    page = null;
    currentKnowledgePageId = next.page_id;
    currentKnowledgeMarkdown = next.markdown;
    currentSourceId = next.source_id;
    currentView = "knowledge";
    const article = showMarkdown(next.markdown, next.title, next.source_id);
    if (!article) return;
    if (api.comparisonSide) {
      const compare = element(
        "button",
        "Select supporting source for comparison",
      );
      compare.dataset.focusId = "compare-supporting-source";
      compare.addEventListener("click", () => {
        const intent = ++comparisonIntent;
        const generation = searchGeneration;
        void api
          .openSource(next.source_id)
          .then((source) => {
            if (
              !disposed &&
              intent === comparisonIntent &&
              generation === searchGeneration &&
              currentKnowledgePageId === next.page_id
            )
              chooseComparisonSource(source.info.source_id, source.info.title);
          })
          .catch((error) => {
            if (
              intent === comparisonIntent &&
              currentKnowledgePageId === next.page_id
            )
              report(error);
          });
      });
      article.prepend(compare);
    }

    const returnLink = element("a", "Return to source page");
    returnLink.href = `../sources/${next.source_id.slice("source-".length)}/index.md`;
    const explore = element("button", "Explore relationships");
    explore.type = "button";
    explore.dataset.focusId = "explore-relationships";
    explore.addEventListener("click", () => {
      pushCurrentState();
      void requestPathPage(
        {
          startPageId: next.page_id,
          startTitle: next.title,
          maxHops: 1,
          pageSize: PATH_PAGE_SIZE,
          relationshipWorkBudget: PATH_WORK_BUDGET,
          requestCursor: null,
          graphRevision: null,
          response: null,
          displayedPaths: [],
          diagnostics: [],
          detailsByTarget: {},
          selectedTargetPageId: null,
          scrollTop: 0,
          staleCursor: false,
        },
        null,
      ).catch(report);
    });
    const query = element("button", "Build Boolean query");
    query.type = "button";
    query.dataset.focusId = "build-boolean-query";
    query.addEventListener("click", () => {
      pushCurrentState();
      showBooleanQuery(newQuery(next.page_id));
    });
    article.prepend(query, explore, returnLink);
    if (api.inspectGaps) main.append(gapInspector(api, next.page_id, report));
    if (next.external_edit_status === "uncertain") {
      const editNotice = element(
        "p",
        "Some external Markdown changes could not be interpreted safely. The owner content is retained; these changes have not been promoted to current facts. Unedited facts continue updating.",
      );
      editNotice.className = "update-status";
      editNotice.setAttribute("role", "status");
      article.prepend(editNotice);
    }
  }

  function showBooleanQuery(state: QueryView) {
    ++searchGeneration;
    queryController?.stop();
    queryView = state;
    currentView = "query";
    page = null;
    currentKnowledgePageId = null;
    currentSourceId = null;
    sources.hidden = true;
    queryController = renderBooleanQuery(main, api, state, {
      active: () => !disposed && currentView === "query" && queryView === state,
      error: report,
      navigate: (result) => {
        pushCurrentState();
        if (result.page_type === "source")
          void api.openSource(result.source_id).then(showPage).catch(report);
        else
          void api
            .openKnowledgePage(result.page_id)
            .then(showKnowledgePage)
            .catch(report);
      },
    });
    syncBackButton();
  }

  function renderPathExplorer(
    state: PathExploreUiState,
    focusSelected = false,
    focusDetailTargetPageId: string | null = null,
  ) {
    currentPathExplore = state;
    page = null;
    currentKnowledgePageId = null;
    currentSourceId = null;
    currentView = "paths";
    sources.hidden = true;
    sourcesButton.setAttribute("aria-expanded", "false");

    const panel = element("section");
    panel.className = "path-explorer";
    panel.setAttribute("aria-label", "Relationship path exploration");
    panel.tabIndex = -1;
    panel.append(element("h1", `Path exploration from ${state.startTitle}`));

    const form = element("form");
    const hopLabel = element("label", "Maximum relationship hops");
    const hopLimit = element("input");
    hopLimit.type = "number";
    hopLimit.min = "1";
    hopLimit.step = "1";
    hopLimit.required = true;
    hopLimit.value = String(state.maxHops);
    hopLabel.append(hopLimit);
    const submit = element("button", "Find paths");
    submit.type = "submit";
    form.append(hopLabel, submit);
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const hops = Number(hopLimit.value);
      if (!Number.isSafeInteger(hops) || hops < 1) {
        message("Choose a whole-number hop depth of at least 1.");
        return;
      }
      state.maxHops = hops;
      state.requestCursor = null;
      state.graphRevision = null;
      state.response = null;
      state.displayedPaths = [];
      state.diagnostics = [];
      state.detailsByTarget = {};
      state.selectedTargetPageId = null;
      state.staleCursor = false;
      state.scrollTop = 0;
      void requestPathPage(state, null).catch(report);
    });
    panel.append(form);

    const scope = element(
      "p",
      `Showing paths up to ${state.maxHops} relationship hops from ${state.startTitle}.`,
    );
    scope.setAttribute("aria-live", "polite");
    panel.append(scope);

    if (state.staleCursor) {
      const stale = element(
        "p",
        "The collection changed while this path search was open. Restart to see current relationships.",
      );
      stale.setAttribute("role", "status");
      const restart = element("button", "Restart exploration");
      restart.type = "button";
      restart.addEventListener("click", () => {
        state.requestCursor = null;
        state.graphRevision = null;
        state.response = null;
        state.displayedPaths = [];
        state.diagnostics = [];
        state.detailsByTarget = {};
        state.selectedTargetPageId = null;
        state.staleCursor = false;
        void requestPathPage(state, null).catch(report);
      });
      panel.append(stale, restart);
    }

    if (state.response) {
      panel.append(
        element(
          "p",
          `${state.response.relationships_examined} relationship records inspected in this batch.`,
        ),
      );
      if (state.diagnostics.length) {
        const missingEndpoints = state.diagnostics.filter(
          (diagnostic) => diagnostic.kind === "missing_endpoint",
        ).length;
        const missingSupports = state.diagnostics.length - missingEndpoints;
        panel.append(
          element(
            "p",
            [
              missingEndpoints > 0
                ? `${missingEndpoints} relationship(s) omitted because an endpoint page is missing.`
                : "",
              missingSupports > 0
                ? `${missingSupports} relationship(s) omitted because supporting source material is unavailable.`
                : "",
            ]
              .filter(Boolean)
              .join(" "),
          ),
        );
      }
    }

    const results = element("div");
    results.className = "path-results";
    results.setAttribute("aria-live", "polite");
    if (state.response && state.displayedPaths.length === 0) {
      results.append(
        element("p", "No connected pages were found in this scope."),
      );
    }
    for (const path of state.displayedPaths) {
      const card = element("article");
      card.className = "path-result";
      card.append(element("h2", path.target_title));
      const openStop = element("button", `Open path stop ${path.target_title}`);
      openStop.type = "button";
      openStop.dataset.pathTargetPageId = path.target_page_id;
      openStop.addEventListener("click", () => {
        state.selectedTargetPageId = path.target_page_id;
        pushCurrentState();
        void api
          .openKnowledgePage(path.target_page_id)
          .then(showKnowledgePage)
          .catch(report);
      });
      card.append(openStop);
      const detailState = state.detailsByTarget[path.target_page_id];
      const inspect = element(
        "button",
        pendingPathDetails.has(path.target_page_id)
          ? "Loading path steps"
          : detailState?.cursor
            ? "Load next path steps"
            : detailState?.complete
              ? "Path details loaded"
              : `Inspect path (${path.step_count} steps)`,
      );
      inspect.type = "button";
      inspect.dataset.pathInspectPageId = path.target_page_id;
      inspect.disabled =
        (detailState?.complete ?? false) ||
        pendingPathDetails.has(path.target_page_id);
      inspect.addEventListener("click", () => {
        void requestPathDetails(state, path, detailState?.cursor ?? null).catch(
          report,
        );
      });
      card.append(inspect);
      const steps = element("ol");
      steps.setAttribute("aria-label", `Path to ${path.target_title}`);
      if (detailState?.rawSteps.length) {
        steps.setAttribute(
          "aria-label",
          detailState.complete
            ? `Path to ${path.target_title}`
            : `Retrieved path steps toward ${path.target_title}`,
        );
      }
      const displayedSteps = detailState
        ? [...detailState.rawSteps].reverse()
        : [];
      const endpointIds = new Set<string>();
      for (const step of displayedSteps) {
        const item = element("li");
        const reverse =
          step.traversal_direction === "against_arrow"
            ? " · traversed against the stored arrow"
            : "";
        const qualifier = step.qualifier ? ` (${step.qualifier})` : "";
        if (step.qualifier || step.evidence_qualifier) {
          item.className = "qualified-relationship";
          item.append(
            element(
              "strong",
              "Qualified relationship — inspect its support and uncertainty.",
            ),
          );
        }
        item.append(
          element(
            "p",
            `${step.from_title} — ${step.kind.replaceAll("_", " ")} → ${step.to_title}${qualifier}${reverse}`,
          ),
          element("blockquote", step.evidence_quote),
        );
        for (const [pageId, title] of [
          [step.from_page_id, step.from_title],
          [step.to_page_id, step.to_title],
        ]) {
          if (endpointIds.has(pageId)) continue;
          endpointIds.add(pageId);
          const endpoint = element("button", `Open path endpoint ${title}`);
          endpoint.type = "button";
          endpoint.dataset.focusId = `path-endpoint:${path.target_page_id}:${pageId}`;
          endpoint.addEventListener("click", () => {
            state.selectedTargetPageId = path.target_page_id;
            pushCurrentState();
            void api
              .openKnowledgePage(pageId)
              .then(showKnowledgePage)
              .catch(report);
          });
          item.append(endpoint);
        }
        const support = element("button", "Read supporting source");
        support.type = "button";
        support.dataset.focusId = `path-support:${path.target_page_id}:${step.from_page_id}:${step.to_page_id}`;
        support.addEventListener("click", () => {
          state.selectedTargetPageId = path.target_page_id;
          pushCurrentState();
          void api
            .openSource(step.source_id)
            .then(showPage)
            .then(() => {
              highlightQuote(step.evidence_quote);
              if (!step.source_is_current)
                message(
                  "This relationship is supported by an earlier retained source version. Open its supporting original to inspect that version.",
                );
            })
            .catch(report);
        });
        item.append(support);
        if (step.evidence_location)
          item.append(element("p", step.evidence_location));
        if (step.evidence_origin)
          item.append(
            element(
              "p",
              `Evidence origin: ${step.evidence_origin}${step.evidence_qualifier ? ` (${step.evidence_qualifier})` : ""}`,
            ),
          );
        if (!step.source_is_current)
          item.append(
            element(
              "p",
              "Supporting evidence comes from an earlier retained source version.",
            ),
          );
        if (step.original_guidance)
          item.append(element("p", step.original_guidance));
        const original = element("button", "Open supporting original");
        original.type = "button";
        original.addEventListener("click", () => {
          const operation = step.source_is_current
            ? api.openOriginalAsset(step.source_id, step.original_asset)
            : api.openOriginalVersion(
                step.source_id,
                step.source_version_id,
                step.original_asset,
              );
          void operation.catch(report);
        });
        item.append(original);
        steps.append(item);
      }
      card.append(steps);
      results.append(card);
    }
    panel.append(results);

    if (state.response?.next_cursor) {
      const more = element("button", "Continue exploring");
      more.type = "button";
      more.addEventListener("click", () => {
        state.requestCursor = state.response?.next_cursor ?? null;
        void requestPathPage(state, state.requestCursor).catch(report);
      });
      panel.append(more);
    }
    main.replaceChildren(panel);
    main.scrollTop = state.scrollTop;
    if (focusDetailTargetPageId) {
      panel
        .querySelector<HTMLButtonElement>(
          `[data-path-inspect-page-id="${CSS.escape(focusDetailTargetPageId)}"]`,
        )
        ?.focus({ preventScroll: true });
    } else if (focusSelected && state.selectedTargetPageId) {
      panel
        .querySelector<HTMLButtonElement>(
          `[data-path-target-page-id="${CSS.escape(state.selectedTargetPageId)}"]`,
        )
        ?.focus({ preventScroll: true });
    } else if (focusSelected) {
      panel.focus({ preventScroll: true });
    }
    syncBackButton();
  }

  async function requestPathPage(
    state: PathExploreUiState,
    continuation: string | null,
    focusSelected = false,
    preserveScroll = false,
  ) {
    ++searchGeneration;
    const requestGeneration = ++pathRequestGeneration;
    currentPathExplore = state;
    currentView = "paths";
    let response: PathExploreResponse;
    try {
      response = await api.explorePaths({
        start_page_id: state.startPageId,
        max_hops: state.maxHops,
        page_size: state.pageSize,
        relationship_work_budget: state.relationshipWorkBudget,
        continuation,
      } satisfies PathExploreRequest);
    } catch (error) {
      if (
        requestGeneration !== pathRequestGeneration ||
        currentPathExplore !== state ||
        currentView !== "paths"
      ) {
        return;
      }
      const detail = error instanceof Error ? error.message : String(error);
      if (
        continuation !== null &&
        /stale.*cursor|cursor.*stale|cursor.*expired|expired.*cursor/i.test(
          detail,
        )
      ) {
        state.requestCursor = null;
        state.graphRevision = null;
        state.response = null;
        state.displayedPaths = [];
        state.diagnostics = [];
        state.detailsByTarget = {};
        state.selectedTargetPageId = null;
        state.staleCursor = true;
        renderPathExplorer(state);
        return;
      }
      throw error;
    }
    if (
      requestGeneration !== pathRequestGeneration ||
      currentPathExplore !== state ||
      currentView !== "paths"
    ) {
      return;
    }
    if (
      state.graphRevision &&
      response.graph_revision !== state.graphRevision &&
      continuation !== null
    ) {
      state.requestCursor = null;
      state.graphRevision = null;
      state.response = null;
      state.displayedPaths = [];
      state.diagnostics = [];
      state.detailsByTarget = {};
      state.selectedTargetPageId = null;
      state.staleCursor = true;
      renderPathExplorer(state);
      return;
    }
    if (
      state.graphRevision &&
      response.graph_revision !== state.graphRevision
    ) {
      state.displayedPaths = [];
      state.diagnostics = [];
      state.detailsByTarget = {};
      state.selectedTargetPageId = null;
    }
    state.graphRevision = response.graph_revision;
    state.requestCursor = continuation;
    state.response = response;
    state.staleCursor = false;
    const diagnostics = new Map(
      state.diagnostics.map((diagnostic) => [
        `${diagnostic.kind}:${diagnostic.relationship_id}`,
        diagnostic,
      ]),
    );
    for (const diagnostic of response.diagnostics) {
      diagnostics.set(
        `${diagnostic.kind}:${diagnostic.relationship_id}`,
        diagnostic,
      );
    }
    state.diagnostics = [...diagnostics.values()];
    const byTarget = new Map(
      state.displayedPaths.map((path) => [path.target_page_id, path]),
    );
    // A same-revision refresh must retain the detail session associated with
    // any partially loaded route; its continuation belongs to that token.
    for (const path of response.paths) {
      if (!byTarget.has(path.target_page_id))
        byTarget.set(path.target_page_id, path);
    }
    state.displayedPaths = [...byTarget.values()];
    if (!preserveScroll) state.scrollTop = 0;
    renderPathExplorer(state, focusSelected);
    message("");
  }

  async function requestPathDetails(
    state: PathExploreUiState,
    path: ExploredPath,
    continuation: string | null,
  ) {
    if (pendingPathDetails.has(path.target_page_id)) return;
    const requestGeneration = pathRequestGeneration;
    state.selectedTargetPageId = path.target_page_id;
    pendingPathDetails.add(path.target_page_id);
    renderPathExplorer(state, false, path.target_page_id);
    let response: PathDetailsResponse;
    try {
      response = await api.explorePathDetails({
        detail_token: path.detail_token,
        continuation,
        work_budget: PATH_WORK_BUDGET,
      });
    } catch (error) {
      if (
        requestGeneration !== pathRequestGeneration ||
        currentPathExplore !== state ||
        currentView !== "paths"
      )
        return;
      const detail = error instanceof Error ? error.message : String(error);
      if (/stale|expired|collection changed|no longer current/i.test(detail)) {
        state.requestCursor = null;
        state.graphRevision = null;
        state.response = null;
        state.displayedPaths = [];
        state.diagnostics = [];
        state.detailsByTarget = {};
        state.selectedTargetPageId = null;
        state.staleCursor = true;
        return;
      }
      throw error;
    } finally {
      pendingPathDetails.delete(path.target_page_id);
      if (currentPathExplore === state && currentView === "paths") {
        renderPathExplorer(
          state,
          state.staleCursor,
          state.staleCursor ? null : path.target_page_id,
        );
      }
    }
    if (
      requestGeneration !== pathRequestGeneration ||
      currentPathExplore !== state ||
      currentView !== "paths"
    )
      return;
    const detailState = state.detailsByTarget[path.target_page_id] ?? {
      rawSteps: [],
      cursor: null,
      complete: false,
    };
    detailState.rawSteps.push(...response.steps);
    detailState.cursor = response.next_cursor;
    detailState.complete = response.complete;
    state.detailsByTarget[path.target_page_id] = detailState;
    renderPathExplorer(
      state,
      response.complete,
      response.complete ? null : path.target_page_id,
    );
  }

  function highlightQuote(quote: string | null | undefined) {
    if (!quote || disposed) return;
    const article = main.querySelector("article");
    if (!article) return;
    const walker = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const node = walker.currentNode;
      const text = node.textContent ?? "";
      const index = text.indexOf(quote);
      if (index < 0 || !node.parentElement) continue;
      const mark = element("mark", quote);
      const before = document.createTextNode(text.slice(0, index));
      const after = document.createTextNode(text.slice(index + quote.length));
      node.parentElement.insertBefore(before, node);
      node.parentElement.insertBefore(mark, node);
      node.parentElement.insertBefore(after, node);
      node.parentElement.removeChild(node);
      mark.scrollIntoView?.({ block: "center" });
      return;
    }
  }

  function renderSearch(
    results: PageSearchResults,
    request: PageSearchRequest,
  ) {
    currentSearch = { ...request, tags: [...request.tags] };
    currentSelectedPageId = null;
    currentView = "search";
    currentSourceId = null;
    currentKnowledgePageId = null;
    sources.hidden = true;
    sourcesButton.setAttribute("aria-expanded", "false");
    const panel = element("section");
    panel.className = "search-panel";
    panel.setAttribute("aria-label", "Search pages");
    const heading = element("h1", "Search your garden");
    const form = element("form");
    form.className = "search-form";
    form.addEventListener("input", () => {
      form.dataset.editing = "true";
    });
    form.addEventListener("change", () => {
      form.dataset.editing = "true";
    });
    const queryLabel = element("label", "Words or title");
    const query = element("input");
    query.type = "search";
    query.name = "query";
    query.value = request.query;
    query.setAttribute("aria-label", "Words or title");
    queryLabel.append(query);
    form.append(queryLabel);

    const modeLabel = element("label", "Search mode");
    const mode = element("select");
    mode.name = "mode";
    mode.setAttribute("aria-label", "Search mode");
    for (const [value, label] of [
      ["keyword", "Words and title"],
      ["meaning", "Remembered meaning"],
    ]) {
      const option = element("option", label);
      option.value = value;
      mode.append(option);
    }
    mode.value = request.mode ?? "keyword";
    modeLabel.append(mode);
    form.append(modeLabel);

    const dates = element("div");
    dates.className = "search-row";
    for (const [name, labelText, value] of [
      ["date_from", "From date", request.date_from ?? ""],
      ["date_to", "To date", request.date_to ?? ""],
    ]) {
      const label = element("label", labelText);
      const input = element("input");
      input.type = "date";
      input.name = name;
      input.value = value;
      input.setAttribute("aria-label", labelText);
      label.append(input);
      dates.append(label);
    }
    form.append(dates);

    const selects = element("div");
    selects.className = "search-row";
    for (const [name, labelText, options, selected] of [
      ["format", "Format", results.available_formats, request.format],
      [
        "processing_status",
        "Processing status",
        results.available_statuses,
        request.processing_status,
      ],
    ] as const) {
      const label = element("label", labelText);
      const select = element("select");
      select.name = name;
      select.setAttribute("aria-label", labelText);
      const any = element("option", "Any");
      any.value = "";
      select.append(any);
      for (const optionValue of options) {
        const option = element("option", optionValue);
        option.value = optionValue;
        select.append(option);
      }
      select.value = selected ?? "";
      label.append(select);
      selects.append(label);
    }
    form.append(selects);

    if (results.available_tags.length) {
      const fieldset = element("fieldset");
      fieldset.className = "tag-filters";
      fieldset.append(element("legend", "Tags"));
      for (const tag of results.available_tags) {
        const label = element("label", `#${tag}`);
        const input = element("input");
        input.type = "checkbox";
        input.name = "tag";
        input.value = tag;
        input.checked = request.tags.includes(tag);
        input.setAttribute("aria-label", `Tag ${tag}`);
        label.prepend(input);
        fieldset.append(label);
      }
      form.append(fieldset);
    }
    const submit = element("button", "Search");
    submit.type = "submit";
    submit.className = "primary";
    form.append(submit);
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const data = new FormData(form);
      const next: PageSearchRequest = {
        query: String(data.get("query") ?? "").trim(),
        mode: String(data.get("mode") ?? "keyword") as "keyword" | "meaning",
        tags: data.getAll("tag").map(String),
        date_from: String(data.get("date_from") ?? "") || null,
        date_to: String(data.get("date_to") ?? "") || null,
        format: String(data.get("format") ?? "") || null,
        processing_status: String(data.get("processing_status") ?? "") || null,
        offset: 0,
      };
      void runSearch(next, false).catch(report);
    });
    panel.append(heading, form);
    if (
      request.mode === "meaning" &&
      results.meaning_search_status &&
      results.meaning_search_status !== "ready"
    ) {
      panel.append(
        element(
          "p",
          results.meaning_search_status === "indexing"
            ? "New sources are still being indexed. You can search earlier pages by meaning."
            : `Meaning search is unavailable: ${results.meaning_search_status}.`,
        ),
      );
    }

    const active = element("div");
    active.className = "active-filters";
    active.setAttribute("aria-label", "Active filters");
    const filters: [string, () => PageSearchRequest][] = [];
    request.tags.forEach((tag) =>
      filters.push([
        `#${tag}`,
        () => ({
          ...request,
          tags: request.tags.filter((x) => x !== tag),
          offset: 0,
        }),
      ]),
    );
    if (request.query)
      filters.push([
        `Words: ${request.query}`,
        () => ({ ...request, query: "", offset: 0 }),
      ]);
    if (request.mode === "meaning")
      filters.push([
        "Meaning search",
        () => ({ ...request, mode: "keyword", offset: 0 }),
      ]);
    if (request.date_from)
      filters.push([
        `From ${request.date_from}`,
        () => ({ ...request, date_from: null, offset: 0 }),
      ]);
    if (request.date_to)
      filters.push([
        `To ${request.date_to}`,
        () => ({ ...request, date_to: null, offset: 0 }),
      ]);
    if (request.format)
      filters.push([
        `Format: ${request.format}`,
        () => ({ ...request, format: null, offset: 0 }),
      ]);
    if (request.processing_status)
      filters.push([
        `Status: ${request.processing_status}`,
        () => ({ ...request, processing_status: null, offset: 0 }),
      ]);
    for (const [name, clear] of filters) {
      const chip = element("button", `${name} ×`);
      chip.type = "button";
      chip.setAttribute("aria-label", `Remove ${name} filter`);
      chip.addEventListener(
        "click",
        () => void runSearch(clear(), false).catch(report),
      );
      active.append(chip);
    }
    if (filters.length) panel.append(active);

    const list = element("div");
    list.className = "search-results";
    list.setAttribute("aria-live", "polite");
    if (!results.pages.length)
      list.append(
        element(
          "p",
          "No matching pages. Try removing a filter or changing your words.",
        ),
      );
    for (const result of results.pages) {
      const card = element("article");
      card.className = "search-result";
      const open = element("button", result.title);
      open.className = "result-title";
      open.type = "button";
      open.dataset.pageId = result.page_id;
      open.addEventListener("focus", () => {
        currentSelectedPageId = result.page_id;
      });
      open.addEventListener("click", () => void openResult(result));
      const meta = element(
        "p",
        `${result.page_type === "source" ? "Source" : result.kind} · ${result.format || "no extension"} · ${result.processing_status}${result.event_date ? ` · ${result.event_date}` : ""}`,
      );
      meta.className = "result-meta";
      const excerpt = element("p", result.excerpt || "No excerpt available.");
      excerpt.className = "result-excerpt";
      card.append(open, meta, excerpt);
      if (result.match_location) {
        const location = result.match_location;
        const basisLabel =
          location.offset_basis === "extracted_pdf_projection"
            ? "extracted PDF text; original opens at the beginning, use the page and region locator"
            : location.offset_basis === "web_visible_text"
              ? "visible web text"
              : location.offset_basis === "extracted_office_projection"
                ? "extracted Office text"
                : location.offset_basis === "extracted_conversation_projection"
                  ? "extracted conversation messages"
                  : "preserved source text";
        const origin = element(
          "p",
          `Evidence · ${basisLabel} · version ${location.source_version_id?.slice(0, 12) ?? "unknown"}${location.line_start ? ` · line ${location.line_start}` : ""}${location.source_location ? ` · ${location.source_location}` : ""}`,
        );
        origin.className = "search-match-origin";
        card.append(origin);
        if (location.source_id !== result.source_id) {
          const supportSource = element("button", "Open supporting source");
          supportSource.type = "button";
          supportSource.addEventListener("click", () => {
            pushCurrentState();
            void api
              .openSource(location.source_id)
              .then(showPage)
              .then(() => highlightQuote(location.quote))
              .catch(report);
          });
          card.append(supportSource);
        }
      }
      if (result.tags.length) {
        const tagLine = element(
          "p",
          result.tags.map((tag) => `#${tag}`).join(" "),
        );
        tagLine.className = "result-tags";
        card.append(tagLine);
      }
      list.append(card);
    }
    panel.append(list);
    const pageControls = element("nav");
    pageControls.className = "search-pagination";
    pageControls.setAttribute("aria-label", "Search result pages");
    if (request.offset > 0) {
      const previous = element("button", "Previous results");
      previous.addEventListener(
        "click",
        () =>
          void runSearch(
            { ...request, offset: Math.max(0, request.offset - 50) },
            false,
          ).catch(report),
      );
      pageControls.append(previous);
    }
    if (results.next_offset !== null) {
      const next = element("button", "Next results");
      next.addEventListener(
        "click",
        () =>
          void runSearch(
            { ...request, offset: results.next_offset! },
            false,
          ).catch(report),
      );
      pageControls.append(next);
    }
    if (pageControls.childElementCount) panel.append(pageControls);
    main.replaceChildren(panel);
    main.scrollTop = 0;
  }

  async function runSearch(request: PageSearchRequest, push: boolean) {
    const generation = ++searchGeneration;
    if (push) pushCurrentState();
    message("Searching pages…");
    const results = await api.searchPages(request);
    if (disposed || generation !== searchGeneration) return false;
    renderSearch(results, request);
    message(
      `${results.pages.length} matching ${results.pages.length === 1 ? "page" : "pages"}.`,
    );
    syncBackButton();
    return true;
  }

  async function openResult(result: PageResult) {
    currentSelectedPageId = result.page_id;
    pushCurrentState();
    message("");
    try {
      if (result.page_type === "knowledge") {
        showKnowledgePage(await api.openKnowledgePage(result.page_id));
      } else {
        showPage(await api.openSource(result.source_id));
      }
      if (
        result.match_location &&
        result.match_location.source_id === result.source_id
      )
        highlightQuote(result.match_location.quote);
      syncBackButton();
    } catch (error) {
      report(error);
    }
  }

  function restoreWindowScroll(top: number) {
    if (window.scrollY !== top || window.scrollX !== 0) window.scrollTo(0, top);
  }

  function restoreSearchPosition(
    state: Extract<NavigationState, { kind: "search" }>,
    focus: boolean,
  ) {
    currentSelectedPageId = state.selectedPageId;
    const selected = currentSelectedPageId
      ? main.querySelector<HTMLButtonElement>(
          `.search-result button[data-page-id="${CSS.escape(currentSelectedPageId)}"]`,
        )
      : null;
    if (selected) {
      if (focus) selected.focus({ preventScroll: true });
    } else if (state.selectedPageId) {
      currentSelectedPageId = null;
      message(
        "The previous selection is no longer in these results. Your search and filters are still here.",
      );
    }
    main.scrollTop = state.scrollTop;
    restoreWindowScroll(state.windowScroll);
  }

  async function refreshSearch(request: PageSearchRequest) {
    // Background refreshes must never submit a draft, take focus from the
    // keyboard user or replace a newer result set that won the race.
    const generation = searchGeneration;
    const form = main.querySelector<HTMLFormElement>(".search-form");
    const focused = () => form?.contains(document.activeElement);
    if (focused()) return false;
    const results = await api.searchPages(request);
    if (
      disposed ||
      generation !== searchGeneration ||
      currentView !== "search" ||
      currentSearch !== request ||
      focused()
    )
      return false;
    const state = captureState();
    if (state?.kind !== "search") return false;
    const focus =
      document.activeElement?.matches(".search-result button[data-page-id]") ??
      false;
    renderSearch(results, request);
    // Refresh the committed results but retain every unsubmitted field, even
    // if a filter option no longer exists in the new collection snapshot.
    if (form?.dataset.editing)
      main.querySelector(".search-form")?.replaceWith(form);
    restoreSearchPosition(state, focus);
    syncBackButton();
    return true;
  }

  async function restoreNavigation(state: NavigationState) {
    const restoration = searchGeneration;
    if (state.kind === "trail") {
      trailController.replace(state.stops, state.selectedStop);
      showTrailOverview();
      if (state.selectedStop)
        trailHost
          .querySelector<HTMLElement>(
            `[data-focus-id="trail-stop-${CSS.escape(state.selectedStop)}"]`,
          )
          ?.focus({ preventScroll: true });
      trailHost.scrollTop = state.panelScroll ?? 0;
      main.scrollTop = state.scrollTop ?? 0;
      restoreWindowScroll(state.windowScroll ?? 0);
      return;
    }
    if (state.kind === "comparison") {
      const controller = showComparison(state.state);
      await controller.ready;
      if (
        disposed ||
        currentView !== "comparison" ||
        comparisonController !== controller
      )
        return;
      main.scrollTop = state.scrollTop;
      restoreWindowScroll(state.windowScroll);
      if (state.focusId)
        main
          .querySelector<HTMLElement>(
            `[data-focus-id="${CSS.escape(state.focusId)}"]`,
          )
          ?.focus({ preventScroll: true });
    } else if (state.kind === "collection") {
      showCollection(state.state);
      main.scrollTop = state.scrollTop;
      restoreWindowScroll(state.windowScroll);
      if (state.focusId)
        main
          .querySelector<HTMLElement>(
            `[data-focus-id="${CSS.escape(state.focusId)}"]`,
          )
          ?.focus({ preventScroll: true });
    } else if (state.kind === "query") {
      if (
        state.state.revision &&
        (await api.pathGraphRevision()) !== state.state.revision
      ) {
        state.state.results = [];
        state.state.diagnostics = [];
        state.state.cursor = null;
        state.state.revision = null;
        state.state.stale = true;
      }
      showBooleanQuery(state.state);
      restoreWindowScroll(state.windowScroll);
    } else if (state.kind === "timeline") {
      await runTimeline(state.request);
      selectedTimelineEntry = state.selectedEntry;
      selectedTimelineAction = state.selectedAction;
      const selected = selectedTimelineEntry
        ? main.querySelector<HTMLButtonElement>(
            `button[data-timeline-entry="${CSS.escape(selectedTimelineEntry)}"][data-timeline-action="${selectedTimelineAction}"]`,
          )
        : null;
      selected?.focus({ preventScroll: true });
      main.scrollTop = state.scrollTop;
      restoreWindowScroll(state.windowScroll);
    } else if (state.kind === "search") {
      if (!(await runSearch(state.request, false))) return;
      restoreSearchPosition(state, true);
    } else if (state.kind === "paths") {
      await requestPathPage(state.state, state.state.requestCursor, true, true);
      main.scrollTop = state.state.scrollTop;
      if (state.focusId)
        root
          .querySelector<HTMLElement>(
            `[data-focus-id="${CSS.escape(state.focusId)}"]`,
          )
          ?.focus({ preventScroll: true });
      restoreWindowScroll(state.windowScroll);
    } else if (state.kind === "source") {
      const next = await api.openSource(state.sourceId);
      if (disposed || restoration !== searchGeneration) return;
      showPage(next);
      const article = main.querySelector<HTMLElement>("article");
      if (article) article.scrollTop = state.scrollTop;
      if (state.focusHref)
        Array.from(main.querySelectorAll<HTMLAnchorElement>("article a"))
          .find(
            (link) =>
              link.getAttribute("href") === state.focusHref &&
              link.textContent === state.focusText,
          )
          ?.focus({ preventScroll: true });
      if (state.focusId)
        main
          .querySelector<HTMLElement>(
            `[data-focus-id="${CSS.escape(state.focusId)}"]`,
          )
          ?.focus({ preventScroll: true });
      restoreWindowScroll(state.windowScroll);
    } else {
      const next = await api.openKnowledgePage(state.pageId);
      if (disposed || restoration !== searchGeneration) return;
      showKnowledgePage(next);
      const article = main.querySelector<HTMLElement>("article");
      if (article) article.scrollTop = state.scrollTop;
      if (state.focusHref)
        Array.from(main.querySelectorAll<HTMLAnchorElement>("article a"))
          .find(
            (link) =>
              link.getAttribute("href") === state.focusHref &&
              link.textContent === state.focusText,
          )
          ?.focus({ preventScroll: true });
      if (state.focusId)
        main
          .querySelector<HTMLElement>(
            `[data-focus-id="${CSS.escape(state.focusId)}"]`,
          )
          ?.focus({ preventScroll: true });
      restoreWindowScroll(state.windowScroll);
    }
  }

  backButton.addEventListener("click", () => {
    const state = navigationHistory.pop();
    syncBackButton();
    if (state) {
      ++searchGeneration;
      void restoreNavigation(state).catch(report);
    }
  });
  timelineButton.addEventListener("click", () => {
    pushCurrentState();
    void runTimeline(
      currentTimeline ?? {
        date_meaning: "source_event",
        order: "ascending",
        query: "",
        tags: [],
        offset: 0,
      },
    ).catch(report);
  });
  collectionButton.addEventListener("click", () => {
    if (currentView !== "collection") pushCurrentState();
    showCollection();
  });
  searchButton.addEventListener("click", () => {
    void runSearch(
      currentSearch ?? {
        query: "",
        tags: [],
        date_from: null,
        date_to: null,
        format: null,
        processing_status: null,
        offset: 0,
      },
      true,
    ).catch(report);
  });

  async function importPaths(paths: string[], method: AcquisitionMethod) {
    if (busy || disposed || paths.length === 0) return;
    busy = true;
    addButton.disabled = true;
    main.setAttribute("aria-busy", "true");
    for (const path of paths.slice(0, 100)) {
      message("Retaining source…");
      try {
        const imported = await api.importSource(path, method);
        showPage(imported);
        message(
          ["text_preserved", "structured_text", "partial_text"].includes(
            imported.info.extraction,
          )
            ? "Source added."
            : `${labels[imported.info.extraction]}. The original is retained.`,
        );
      } catch (error) {
        report(error);
      }
    }
    if (paths.length > 100)
      message(
        "Added the first 100 files. Drop the remaining files to continue.",
      );
    busy = false;
    if (!disposed) {
      addButton.disabled = false;
      main.removeAttribute("aria-busy");
    }
  }

  addButton.addEventListener("click", () => {
    void api
      .chooseFile()
      .then((path) => (path ? importPaths([path], "picker") : undefined))
      .catch(report);
  });

  addRepositoryButton.addEventListener("click", () => {
    if (busy || disposed) return;
    void api
      .chooseRepositoryDirectory()
      .then(async (path) => {
        if (!path || disposed) return;
        busy = true;
        addRepositoryButton.disabled = true;
        addButton.disabled = true;
        main.setAttribute("aria-busy", "true");
        message("Reading repository files…");
        const imported = await api.importRepository(path);
        const lastSource = imported.sources.at(-1);
        if (lastSource) showPage(await api.openSource(lastSource.source_id));
        if (imported.exclusions.length) {
          const details = imported.exclusions
            .map(({ relative_path, reason }) => `${relative_path} (${reason})`)
            .join(", ");
          message(
            `Repository imported. Excluded members: ${details}. These paths were not followed or imported.`,
          );
        } else {
          message(
            `Repository imported. ${imported.sources.length} file(s) added.`,
          );
        }
      })
      .catch(report)
      .finally(() => {
        busy = false;
        if (!disposed) {
          addRepositoryButton.disabled = false;
          addButton.disabled = false;
          main.removeAttribute("aria-busy");
        }
      });
  });

  function setUrlOpen(open: boolean) {
    urlForm.hidden = !open;
    addUrlButton.setAttribute("aria-expanded", String(open));
  }
  setUrlOpen(false);
  addUrlButton.addEventListener("click", () => {
    setUrlOpen(urlForm.hidden);
    if (!urlForm.hidden) {
      urlInput.focus();
      void refreshUrlQueue();
    }
  });
  cancelUrl.addEventListener("click", () => {
    setUrlOpen(false);
    addUrlButton.focus();
    urlInput.value = "";
    message("");
  });
  urlForm.addEventListener("submit", (event) => {
    event.preventDefault();
    if (busy || disposed || !urlForm.reportValidity()) return;
    busy = true;
    acquireUrl.disabled = true;
    main.setAttribute("aria-busy", "true");
    message("Retrieving the supplied page…");
    void api
      .importUrl(urlInput.value)
      .then((imported) => {
        showPage(imported);
        urlInput.value = "";
        setUrlOpen(false);
        message("Page retained. Linked destinations were not retrieved.");
      })
      .catch((error: unknown) => {
        report(error);
        void refreshUrlQueue();
      })
      .finally(() => {
        busy = false;
        if (!disposed) {
          acquireUrl.disabled = false;
          main.removeAttribute("aria-busy");
        }
      });
  });

  function sourceButton(source: SourceSummary) {
    const button = element("button", source.title);
    button.dataset.sourceId = source.source_id;
    button.addEventListener("click", () => {
      message("");
      void api.openSource(source.source_id).then(showPage).catch(report);
    });
    return button;
  }

  async function loadSources(offset: number, focus = true) {
    const generation = ++sourcesGeneration;
    if (focus) sourcesNavigationPending = true;
    let listing;
    try {
      listing = await api.listSources(offset);
    } finally {
      if (focus && generation === sourcesGeneration)
        sourcesNavigationPending = false;
    }
    if (
      disposed ||
      generation !== sourcesGeneration ||
      (!focus && sources.hidden)
    )
      return;
    const fingerprint = JSON.stringify([offset, listing]);
    if (!focus && fingerprint === sourcesFingerprint) {
      await refreshWatches(false);
      return;
    }
    sourcesOffset = offset;
    sourcesFingerprint = fingerprint;
    const focusedId = (document.activeElement as HTMLElement | null)?.dataset
      .sourceId;
    const heading = element("h2", "Sources");
    sources.replaceChildren(heading);
    if (api.listRemovedSources && api.restoreRemovedSource) {
      const recovery = element("details");
      recovery.append(element("summary", "Recover removed sources"));
      recovery.addEventListener("toggle", async () => {
        if (!recovery.open) return;
        try {
          const removed = await api.listRemovedSources!();
          recovery.replaceChildren(
            element("summary", "Recover removed sources"),
          );
          recovery.append(
            element(
              "p",
              "Restore the source and its retained version history. Knowledge will be rebuilt from the restored source.",
            ),
          );
          if (!removed.length)
            recovery.append(element("p", "No recovery copies."));
          for (const item of removed) {
            const restore = element("button", `Restore ${item.title}`);
            restore.addEventListener("click", async () => {
              restore.disabled = true;
              try {
                showPage(await api.restoreRemovedSource!(item.recovery_id));
                message("Source restored.");
              } catch (error) {
                restore.disabled = false;
                report(error);
              }
            });
            recovery.append(restore);
          }
        } catch (error) {
          report(error);
        }
      });
      sources.append(recovery);
    }
    const watched = element("section");
    watched.setAttribute("aria-label", "Watched directories");
    sources.append(watched);
    const repositories = element("section");
    repositories.setAttribute("aria-label", "Repositories");
    sources.append(repositories);
    void refreshWatches().catch(report);
    if (listing.sources.length === 0)
      sources.append(element("p", "No sources yet."));
    for (const source of listing.sources) sources.append(sourceButton(source));
    if (offset > 0) {
      const previous = element("button", "Previous sources");
      previous.addEventListener("click", () => {
        void loadSources(Math.max(0, offset - 50)).catch(report);
      });
      sources.append(previous);
    }
    if (listing.next_offset !== null) {
      const more = element("button", "More sources");
      more.addEventListener("click", () => {
        void loadSources(listing.next_offset!).catch(report);
      });
      sources.append(more);
    }
    sources.hidden = false;
    sourcesButton.setAttribute("aria-expanded", "true");
    if (focus) sources.querySelector("button")?.focus();
    else if (focusedId)
      sources
        .querySelector<HTMLElement>(
          `[data-source-id="${CSS.escape(focusedId)}"]`,
        )
        ?.focus();
  }
  async function refreshWatches(includeRepositories = true) {
    if (api.listWatchedDirectories) {
      const watches = await api.listWatchedDirectories();
      if (disposed) return;
      const section = sources.querySelector(
        '[aria-label="Watched directories"]',
      );
      section?.replaceChildren();
      for (const watch of watches) {
        const row = element("div");
        row.append(
          element(
            "p",
            `${watch.path} · ${watch.state}${watch.state === "scanning" ? ` · ${watch.processed_files} files processed` : ""}${watch.detail ? ` · ${watch.detail}` : ""}`,
          ),
        );
        if (api.unregisterWatchedDirectory) {
          const removal = element("details");
          removal.append(element("summary", "Remove watched directory"));
          removal.append(
            element(
              "p",
              "This stops watching the directory and withdraws evidence acquired only through this registration. The original files remain in place and recovery copies are kept.",
            ),
          );
          const confirm = element("button", "Confirm directory removal");
          confirm.addEventListener("click", async () => {
            confirm.disabled = true;
            try {
              await api.unregisterWatchedDirectory!(watch.watch_id);
              sourcesFingerprint = "";
              await loadSources(0, false);
              message("Watched directory removed.");
            } catch (error) {
              confirm.disabled = false;
              report(error);
            }
          });
          removal.append(confirm);
          row.append(removal);
        }
        section?.append(row);
      }
    }
    if (includeRepositories && api.listRepositories) {
      const records = await api.listRepositories();
      if (disposed) return;
      const section = sources.querySelector('[aria-label="Repositories"]');
      section?.replaceChildren();
      for (const repository of records) {
        const row = element("div");
        row.append(element("p", `${repository.path} · ${repository.state}`));
        if (repository.state === "legacy_ambiguous") {
          row.append(
            element(
              "p",
              "This older repository's ownership is ambiguous. Its sources are retained and cannot be removed automatically.",
            ),
          );
        } else if (api.unregisterRepository) {
          const removal = element("details");
          removal.append(element("summary", "Remove repository"));
          removal.append(
            element(
              "p",
              "This withdraws evidence acquired only through this registration. The original repository remains in place and recovery copies are kept.",
            ),
          );
          const confirm = element("button", "Confirm repository removal");
          confirm.addEventListener("click", async () => {
            confirm.disabled = true;
            try {
              await api.unregisterRepository!(repository.repository_id);
              sourcesFingerprint = "";
              await loadSources(0, false);
              message("Repository removed.");
            } catch (error) {
              confirm.disabled = false;
              report(error);
            }
          });
          removal.append(confirm);
          row.append(removal);
        }
        section?.append(row);
      }
    }
  }
  watchButton.addEventListener("click", () => {
    if (watchButton.disabled) return;
    watchButton.disabled = true;
    void api.chooseDirectory!()
      .then(async (path) => {
        if (!path || disposed) return;
        await api.watchDirectory!(path);
        message(
          "Directory selected. Files will be imported and kept current automatically.",
        );
      })
      .catch(report)
      .finally(() => {
        watchButton.disabled = false;
      });
  });
  sourcesButton.addEventListener("click", () => {
    if (!sources.hidden) {
      sources.hidden = true;
      sourcesButton.setAttribute("aria-expanded", "false");
    } else {
      void loadSources(0).catch(report);
    }
  });
  function dismissPanel(event: KeyboardEvent) {
    if (event.key !== "Escape" || event.defaultPrevented || event.isComposing)
      return;
    const target = event.target as Node;
    if (!urlForm.hidden && urlForm.contains(target)) {
      setUrlOpen(false);
      addUrlButton.focus();
    } else if (
      !setup.hidden &&
      (setup.contains(target) || target === setupButton)
    ) {
      setup.hidden = true;
      setupButton.setAttribute("aria-expanded", "false");
      setupButton.focus();
    } else if (!sources.hidden || sourcesNavigationPending) {
      sourcesGeneration++;
      sourcesNavigationPending = false;
      sources.hidden = true;
      sourcesButton.setAttribute("aria-expanded", "false");
      sourcesButton.focus();
    } else return;
    event.preventDefault();
  }
  root.addEventListener("keydown", dismissPanel);

  const unlisten = await api.onDrop((paths) => {
    void importPaths(paths, "drop");
  });
  const restored = readNavigation();
  if (restored) {
    const generation = searchGeneration;
    try {
      await restoreNavigation(restored);
      syncBackButton();
    } catch (error) {
      const pageFailed =
        restored.kind === "source" || restored.kind === "knowledge";
      if (pageFailed && generation === searchGeneration && !disposed) {
        const previous = navigationHistory.pop();
        persistNavigation(null);
        if (previous) {
          try {
            await restoreNavigation(previous);
            message(
              "The last page could not be opened. Your previous view has been restored. " +
                String(error),
            );
          } catch (fallbackError) {
            report(fallbackError);
          }
        } else report(error);
      } else if (!pageFailed) report(error);
    }
  }
  if (
    (!restored || currentView === "empty") &&
    api.collectionGroups &&
    api.collectionMembers
  )
    showCollection();
  let collectionRevision: number | null = null;
  let refreshingCollection = false;
  async function refreshCollection() {
    if (!api.collectionStatus || refreshingCollection || disposed) return;
    refreshingCollection = true;
    try {
      const status = await api.collectionStatus();
      if (disposed) return;
      collectionDiagnostics.hidden = status.diagnostics.length === 0;
      collectionDiagnostics.replaceChildren(
        element("summary", "External file diagnostics"),
      );
      for (const diagnostic of status.diagnostics.slice(0, 100)) {
        const row = element(
          "p",
          `${diagnostic.paths.join(", ")}: ${diagnostic.detail}`,
        );
        if (api.openCollectionFile)
          for (const path of diagnostic.paths) {
            const open = element("button", `Open ${path}`);
            open.addEventListener(
              "click",
              () => void api.openCollectionFile!(path).catch(report),
            );
            row.append(open);
          }
        collectionDiagnostics.append(row);
      }
      const changed =
        collectionRevision !== null && status.revision !== collectionRevision;
      if (!status.complete) return;
      if (!changed) {
        collectionRevision = status.revision;
        return;
      }
      const knowledgeId = currentKnowledgePageId;
      if (knowledgeId) {
        const next = await api.openKnowledgePage(knowledgeId);
        if (!disposed && currentKnowledgePageId === knowledgeId) {
          if (next.markdown !== currentKnowledgeMarkdown)
            refreshArticle(() => showKnowledgePage(next));
        }
      } else if (currentView === "search" && currentSearch) {
        if (!(await refreshSearch(currentSearch))) return;
      }
      // Only acknowledge a revision after the reader has applied it. A
      // focused form or a superseded request leaves it for the next poll.
      collectionRevision = status.revision;
    } catch (error) {
      report(error);
    } finally {
      refreshingCollection = false;
    }
  }
  await refreshCollection();
  const refreshTimer = window.setInterval(() => {
    if (!disposed && currentView === "comparison")
      comparisonController?.refresh();
    if (!disposed && currentView === "collection")
      void collectionController?.refresh();
    void refreshCollection();
    if (!sources.hidden && !refreshingSources && !sourcesNavigationPending) {
      refreshingSources = true;
      void loadSources(sourcesOffset, false)
        .catch(report)
        .finally(() => {
          refreshingSources = false;
        });
    }
    if (!urlForm.hidden) void refreshUrlQueue();
    const knowledgeId = currentKnowledgePageId;
    if (
      api.listWatchedDirectories &&
      currentView === "knowledge" &&
      knowledgeId
    ) {
      const generation = ++knowledgeRefreshGeneration;
      const navigation = searchGeneration;
      void api
        .openKnowledgePage(knowledgeId)
        .then((next) => {
          if (
            disposed ||
            currentView !== "knowledge" ||
            generation < knowledgeRefreshApplied ||
            navigation !== searchGeneration ||
            currentKnowledgePageId !== knowledgeId
          )
            return;
          knowledgeRefreshApplied = generation;
          if (next.markdown === currentKnowledgeMarkdown) return;
          refreshArticle(() => showKnowledgePage(next));
        })
        .catch(async (error) => {
          if (
            disposed ||
            currentView !== "knowledge" ||
            generation < knowledgeRefreshApplied ||
            navigation !== searchGeneration ||
            currentKnowledgePageId !== knowledgeId
          )
            return;
          if (
            !disposed &&
            currentView === "knowledge" &&
            generation >= knowledgeRefreshApplied &&
            navigation === searchGeneration &&
            api.retainedSourceExists &&
            currentSourceId &&
            !(await api.retainedSourceExists(currentSourceId)) &&
            currentView === "knowledge" &&
            generation >= knowledgeRefreshApplied &&
            navigation === searchGeneration &&
            currentKnowledgePageId === knowledgeId
          ) {
            clearRemovedPage();
          } else report(error);
        })
        .catch(report);
    }
    const query = queryView;
    if (currentView === "query" && query?.revision && !query.stale) {
      const revision = query.revision;
      void api
        .pathGraphRevision()
        .then((next) => {
          if (
            !disposed &&
            currentView === "query" &&
            queryView === query &&
            query.revision === revision &&
            next !== revision
          )
            queryController?.invalidate();
        })
        .catch(report);
    }
    const paths = currentPathExplore;
    if (currentView === "paths" && paths?.graphRevision && !paths.staleCursor) {
      const revision = paths.graphRevision;
      void api
        .pathGraphRevision()
        .then((currentRevision) => {
          if (
            disposed ||
            currentView !== "paths" ||
            currentPathExplore !== paths ||
            paths.graphRevision !== revision ||
            currentRevision === revision
          )
            return;
          ++pathRequestGeneration;
          paths.requestCursor = null;
          paths.graphRevision = null;
          paths.response = null;
          paths.displayedPaths = [];
          paths.detailsByTarget = {};
          paths.diagnostics = [];
          paths.selectedTargetPageId = null;
          paths.staleCursor = true;
          renderPathExplorer(paths, true);
        })
        .catch(report);
    }
    const current = page;
    const updating = ["pending", "processing"].includes(
      current?.info.update_status ?? "",
    );
    if (
      !current ||
      disposed ||
      currentView !== "source" ||
      currentSourceId !== current.info.source_id ||
      (!api.listWatchedDirectories &&
        ((current.info.semantic_state === "complete" && !updating) ||
          current.info.semantic_state === "failed" ||
          current.info.semantic_state === "unavailable"))
    )
      return;
    const generation = ++sourceRefreshGeneration;
    const navigation = searchGeneration;
    const stillCurrent = () =>
      !disposed &&
      currentView === "source" &&
      currentSourceId === current.info.source_id &&
      page === current &&
      generation >= sourceRefreshApplied &&
      navigation === searchGeneration;
    void api
      .openSource(current.info.source_id)
      .then((next) => {
        if (!stillCurrent()) return;
        sourceRefreshApplied = generation;
        if (
          next.info.semantic_state === current.info.semantic_state &&
          next.info.update_status === current.info.update_status &&
          next.info.semantic_error === current.info.semantic_error &&
          next.markdown === current.markdown &&
          next.info.knowledge_pages.length ===
            current.info.knowledge_pages.length
        )
          return;
        refreshArticle(() => showPage(next));
      })
      .catch(async (error) => {
        if (!stillCurrent()) return;
        if (
          stillCurrent() &&
          api.retainedSourceExists &&
          !(await api.retainedSourceExists(current.info.source_id)) &&
          stillCurrent()
        )
          clearRemovedPage();
        else report(error);
      })
      .catch(report);
  }, 3000);
  function clearRemovedPage() {
    if (disposed) return;
    page = null;
    currentKnowledgePageId = null;
    currentSourceId = null;
    currentView = "empty";
    main.replaceChildren(
      element(
        "p",
        "This source was removed. Knowledge supported only by this source has been removed.",
      ),
    );
    message("Source removed.");
  }
  // A reader can scroll or move keyboard focus without navigating again.
  // Coalesce movement and flush the last position on close or page suspension.
  let savePositionTimer: number | undefined;
  function savePosition() {
    window.clearTimeout(savePositionTimer);
    savePositionTimer = undefined;
    if (!disposed && currentView !== "empty") persistNavigation(captureState());
  }
  function queuePositionSave() {
    if (savePositionTimer === undefined)
      savePositionTimer = window.setTimeout(savePosition, 200);
  }
  root.addEventListener("focusin", queuePositionSave);
  root.addEventListener("scroll", queuePositionSave, true);
  window.addEventListener("scroll", queuePositionSave);
  window.addEventListener("pagehide", savePosition);
  document.addEventListener("visibilitychange", savePosition);
  return () => {
    savePosition();
    disposed = true;
    root.removeEventListener("focusin", queuePositionSave);
    root.removeEventListener("scroll", queuePositionSave, true);
    window.removeEventListener("scroll", queuePositionSave);
    window.removeEventListener("pagehide", savePosition);
    document.removeEventListener("visibilitychange", savePosition);
    window.clearInterval(refreshTimer);
    root.removeEventListener("keydown", dismissPanel);
    unlisten();
    root.replaceChildren();
  };
}
