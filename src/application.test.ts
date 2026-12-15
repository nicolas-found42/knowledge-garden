import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  statSync,
  renameSync,
  rmSync,
  writeFileSync,
  existsSync,
  copyFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { marked } from "marked";
import { afterEach, beforeAll, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/dom";
import userEvent from "@testing-library/user-event";
import { mountReader } from "./reader";
import type { GardenApi, KnowledgePage, SourceList, SourcePage } from "./api";

const manifest = join(process.cwd(), "src-tauri/Cargo.toml");
const driver = join(
  process.env.CARGO_TARGET_DIR ?? join(process.cwd(), "src-tauri/target"),
  "debug/examples/application_driver",
);

beforeAll(() => {
  execFileSync(
    "cargo",
    [
      "build",
      "--locked",
      "--quiet",
      "--manifest-path",
      manifest,
      "--example",
      "application_driver",
    ],
    { timeout: 180_000 },
  );
}, 180_000);

let dispose: (() => void) | undefined;
let workspace: string | undefined;
afterEach(() => {
  dispose?.();
  document.body.replaceChildren();
  localStorage.clear();
  if (workspace) rmSync(workspace, { recursive: true, force: true });
});

it("shows a real watched directory disconnect and reconnect while retained originals remain openable", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-watch-test-"));
  const incoming = join(workspace, "incoming");
  const disconnected = join(workspace, "disconnected");
  const collection = join(workspace, "collection");
  mkdirSync(incoming);
  writeFileSync(join(incoming, "V17.txt"), "Observation V17 at Riverside.");
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  const unsupported = async (): Promise<never> => {
    throw new Error("Outside this fixture's reader path");
  };
  let original: string | undefined;
  const api: GardenApi = {
    chooseDirectory: async () => incoming,
    watchDirectory: async (path) => call("watch", path),
    listWatchedDirectories: async () => call("watches"),
    listSources: async (offset) => call("list", String(offset)),
    openSource: async (id) => call("open", id),
    openOriginal: async (id) => {
      original = call("original", id);
    },
    onDrop: async () => () => {},
    chooseFile: unsupported,
    chooseRepositoryDirectory: unsupported,
    importSource: unsupported,
    importRepository: unsupported,
    importUrl: unsupported,
    listUrlAcquisitions: async () => [],
    searchPages: unsupported,
    queryPages: unsupported,
    cancelQuery: unsupported,
    pathGraphRevision: unsupported,
    explorePaths: unsupported,
    explorePathDetails: unsupported,
    openKnowledgePage: unsupported,
    openOriginalVersion: unsupported,
    openOriginalAsset: unsupported,
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Watch directory" }));
  await screen.findByText(/Directory selected/);
  call("watch-step");
  renameSync(incoming, disconnected);
  call("watch-step");
  await user.click(screen.getByRole("button", { name: "Sources" }));
  expect(await screen.findByText(/incoming.*unavailable/)).toBeTruthy();
  await user.click(screen.getByRole("button", { name: /V17/ }));
  await user.click(screen.getByRole("link", { name: "Open original" }));
  expect(readFileSync(original!, "utf8")).toBe("Observation V17 at Riverside.");
  renameSync(disconnected, incoming);
  call("watch-step");
  rmSync(join(incoming, "V17.txt"));
  call("watch-step");
  expect(existsSync(original!)).toBe(true);
  call("watch-step");
  expect(existsSync(original!)).toBe(false);
  expect(call<SourceList>("list", "0").sources).toHaveLength(0);
});

it("imports a real temporary source through the reader and preserves visible content, Markdown, original bytes, restart and index recovery", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-app-test-"));
  const collection = join(workspace, "collection");
  const source = join(workspace, "Riverside notes.txt");
  const bytes = Buffer.from(
    "Observation V17 took place at Riverside on May 17, 2024.\r\n",
  );
  writeFileSync(source, bytes);
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  let selected: SourcePage | undefined;
  let dropFiles: ((paths: string[]) => void) | undefined;
  let openedOriginal: string | undefined;
  const api: GardenApi = {
    chooseFile: async () => source,
    chooseRepositoryDirectory: async () => null,
    importSource: async (path, method) => {
      selected = call<SourcePage>("import", path, method);
      return selected;
    },
    importRepository: async () => ({
      repository_id: "repository-test",
      sources: [],
      exclusions: [],
    }),
    importUrl: async () => {
      throw new Error(
        "URL retrieval is exercised through the desktop API adapter.",
      );
    },
    listUrlAcquisitions: async () => [],
    listSources: async (offset) => call<SourceList>("list", String(offset)),
    searchPages: async () => ({
      pages: [],
      next_offset: null,
      available_tags: [],
      available_formats: [],
      available_statuses: [],
    }),
    queryPages: async () => ({
      results: [],
      graph_revision: "revision-1",
      next_cursor: null,
      complete: true,
      work_units: 0,
      diagnostics: [],
    }),
    cancelQuery: async () => {},
    pathGraphRevision: async () => call("path-revision"),
    explorePaths: async (request) => call("paths", JSON.stringify(request)),
    explorePathDetails: async (request) =>
      call("path-details", JSON.stringify(request)),
    openSource: async (id) => call<SourcePage>("open", id),
    openKnowledgePage: async (id) => call("knowledge", id),
    openOriginal: async (id) => {
      openedOriginal = call<string>("original", id);
    },
    openOriginalVersion: async (id, versionId, asset) => {
      openedOriginal = call<string>("original-version", id, versionId, asset);
    },
    openOriginalAsset: async (id, asset) => {
      openedOriginal = call<string>("original-asset", id, asset);
    },
    onDrop: async (handler) => {
      dropFiles = handler;
      return () => {};
    },
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Add source" }));
  await screen.findByRole("heading", { name: "Riverside notes" });
  expect(
    screen.getByText(
      "Observation V17 took place at Riverside on May 17, 2024.",
    ),
  ).toBeTruthy();
  await user.click(screen.getByRole("link", { name: "Open original" }));
  expect(readFileSync(openedOriginal!)).toEqual(bytes);
  expect(readFileSync(source)).toEqual(bytes);
  const pagePath = join(
    collection,
    "sources",
    selected!.info.source_id.slice("source-".length),
    "index.md",
  );
  const markdown = readFileSync(pagePath, "utf8");
  expect(markdown).toContain("Source text · lines 1–1");
  expect(markdown).toContain("[Open original](original.txt)");
  const identity = selected!.info.page_id;

  dispose();
  rmSync(join(collection, ".derived"), { recursive: true });
  // Each operation opens the collection in a fresh process, exercising disk restart.
  dispose = await mountReader(root, api);
  expect(screen.getByRole("heading", { name: "Riverside notes" })).toBeTruthy();
  dropFiles!([source]);
  await waitFor(() =>
    expect(screen.getByRole("status").textContent).toBe("Source added."),
  );
  expect(selected!.info.page_id).toBe(identity);
  expect(call<SourceList>("list", "0").sources).toHaveLength(1);
  expect(selected!.info.versions_seen).toHaveLength(1);
  const reimportedMarkdown = readFileSync(pagePath, "utf8");
  expect(reimportedMarkdown).toContain("Source text · lines 1–1");
  expect(reimportedMarkdown).toContain(
    "Observation V17 took place at Riverside",
  );
  expect(readFileSync(openedOriginal!)).toEqual(bytes);

  const unsupported = join(workspace, "unsupported.bin");
  const binary = Buffer.from([0, 255, 128, 1]);
  writeFileSync(unsupported, binary);
  dropFiles!([unsupported]);
  await screen.findByRole("heading", { name: "unsupported" });
  expect(screen.getByText(/Text is unavailable/)).toBeTruthy();
  expect(selected!.info.extraction).toBe("unsupported");
  await user.click(screen.getByRole("link", { name: "Open original" }));
  expect(readFileSync(openedOriginal!)).toEqual(binary);
}, 30_000);

it("preserves literal tool names and linked-only URL occurrences when reading acquired conversation knowledge", async () => {
  workspace = mkdtempSync(
    join(tmpdir(), "knowledge-garden-conversation-reader-"),
  );
  const collection = join(workspace, "collection");
  const fixture = join(
    process.cwd(),
    "src-tauri/tests/fixtures/conversations/plan-rollout-shape-v2.jsonl",
  );
  const bytes = readFileSync(fixture);
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 30_000,
      }),
    );
  let imported: SourcePage | undefined;
  let original: string | undefined;
  let urlAcquisitionCalls = 0;
  const api: GardenApi = {
    chooseFile: async () => fixture,
    chooseRepositoryDirectory: async () => null,
    importSource: async (path) => {
      imported = call<SourcePage>("conversation-recorded-import", path);
      return imported;
    },
    importRepository: async () => ({
      repository_id: "repository-test",
      sources: [],
      exclusions: [],
    }),
    importUrl: async () => {
      urlAcquisitionCalls += 1;
      throw new Error("This fixture supplies no URL destination.");
    },
    listUrlAcquisitions: async () => [],
    listSources: async (offset) => call<SourceList>("list", String(offset)),
    searchPages: async () => ({
      pages: [],
      next_offset: null,
      available_tags: [],
      available_formats: [],
      available_statuses: [],
    }),
    queryPages: async () => ({
      results: [],
      graph_revision: "revision-1",
      next_cursor: null,
      complete: true,
      work_units: 0,
      diagnostics: [],
    }),
    cancelQuery: async () => {},
    pathGraphRevision: async () => call("path-revision"),
    explorePaths: async (request) => call("paths", JSON.stringify(request)),
    explorePathDetails: async (request) =>
      call("path-details", JSON.stringify(request)),
    openSource: async (id) => call<SourcePage>("open", id),
    openKnowledgePage: async (id) => call<KnowledgePage>("knowledge", id),
    openOriginal: async (id) => {
      original = call<string>("original", id);
    },
    openOriginalVersion: async (id, version, asset) => {
      original = call<string>("original-version", id, version, asset);
    },
    openOriginalAsset: async (id, asset) => {
      original = call<string>("original-asset", id, asset);
    },
    onDrop: async () => () => {},
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Add source" }));
  expect(imported?.info.semantic_state).toBe("complete");
  const reference = screen.getByRole("link", {
    name: "https://example.invalid/plan",
  });
  expect(reference.getAttribute("href")).toBe("https://example.invalid/plan");
  expect(reference.parentElement?.textContent).toContain("user-1");
  expect(reference.parentElement?.textContent).toContain("role=user");
  await user.click(reference);
  await screen.findByText("This reference is preserved in the Markdown page.");
  expect(urlAcquisitionCalls).toBe(0);
  expect(call<SourceList>("list", "0").sources).toHaveLength(1);
  const label = "Message call-check-1 in 11111111-1111-4111-8111-111111111111";
  await user.click(await screen.findByRole("link", { name: label }));
  const article = await screen.findByRole("article", { name: label });
  expect(article.textContent).toContain(
    'Tool call deploy_check arguments: {"plan":"Birch"}',
  );
  expect(article.textContent).toContain(
    "not an independently observed external fact",
  );
  expect(article.textContent).toContain("tool_call");
  await user.click(
    screen.getAllByRole("link", { name: "Retained original" })[0]!,
  );
  expect(readFileSync(original!)).toEqual(bytes);
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(
    await screen.findByRole("article", { name: "plan-rollout-shape-v2" }),
  ).toBeTruthy();
  expect(readFileSync(fixture)).toEqual(bytes);
}, 30_000);

it("imports labeled DOCX and PPTX through the public reader with distinct located channels, qualifications, coverage gaps and unchanged originals", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-office-test-"));
  const collection = join(workspace, "collection");
  const fixtures = join(
    process.cwd(),
    "src-tauri/tests/fixtures/office/source",
  );
  const docx = join(fixtures, "field-visit.docx");
  const pptx = join(fixtures, "visit-summary.pptx");
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  const docxBytes = readFileSync(docx);
  const pptxBytes = readFileSync(pptx);
  const doc = call<SourcePage>("import", docx, "picker");
  expect(doc.info.extraction).toBe("partial_text");
  expect(doc.body).toContain("Observed results");
  expect(doc.body).toContain("12 visits, excluding two unverified reports.");
  expect(doc.body).toContain(
    "Counts include only visits confirmed by two observers.",
  );
  expect(doc.body).toContain("Measure");
  expect(doc.body).toContain("Result");
  expect(doc.body).toContain("https://example.invalid/unacquired-methods");
  expect(doc.body).not.toContain("unacquired methods were fetched");
  expect(doc.body).toContain("embedded object");
  expect(doc.info.extraction_coverage).toEqual(
    expect.arrayContaining([
      expect.objectContaining({ scope: "main_document", status: "partial" }),
      expect.objectContaining({ scope: "tables", status: "complete" }),
      expect.objectContaining({ scope: "embedded_object", status: "partial" }),
    ]),
  );
  expect(readFileSync(call<string>("original", doc.info.source_id))).toEqual(
    docxBytes,
  );

  const deck = call<SourcePage>("import", pptx, "picker");
  expect(deck.info.extraction).toBe("partial_text");
  expect(deck.body).toContain("Slide 1");
  expect(deck.body).toContain("Visible slide text");
  expect(deck.body).toContain("12 visits");
  expect(deck.body).toContain("Speaker notes");
  expect(deck.body).toContain(
    "An unconfirmed correction suggests the count may be 14 visits.",
  );
  expect(deck.body.indexOf("Visible slide text")).toBeLessThan(
    deck.body.indexOf("Speaker notes"),
  );
  expect(deck.body).toContain("https://example.invalid/linked-method");
  expect(deck.info.extraction_coverage).toEqual(
    expect.arrayContaining([
      expect.objectContaining({ scope: "slide_text", status: "complete" }),
      expect.objectContaining({ scope: "speaker_notes", status: "complete" }),
      expect.objectContaining({ scope: "embedded_object", status: "partial" }),
    ]),
  );
  expect(readFileSync(call<string>("original", deck.info.source_id))).toEqual(
    pptxBytes,
  );

  const reopened = call<SourcePage>("open", deck.info.source_id);
  expect(reopened.body).toBe(deck.body);
  for (const [fixture, imported] of [
    [docx, doc],
    [pptx, deck],
  ] as const) {
    const semantic = call<SourcePage>(
      "office-recorded-import",
      fixture,
      "picker",
    );
    expect(semantic.info.semantic_state).toBe("complete");
    expect(semantic.info.knowledge_pages).toHaveLength(1);
    const evidencePage = call<{
      markdown: string;
    }>("knowledge", semantic.info.knowledge_pages[0].page_id);
    expect(evidencePage.markdown).toContain(
      "offset_basis: extracted_office_projection",
    );
    expect(evidencePage.markdown).toContain("source_location:");
    expect(evidencePage.markdown).toContain(
      fixture.endsWith(".docx")
        ? "DOCX table 1 row 2; channel=table"
        : "PPTX slide 1 speaker note 1",
    );
    expect(evidencePage.markdown).toContain(
      "offsets are not original package byte offsets",
    );
    expect(evidencePage.markdown).toContain("extracted projection lines");
    expect(evidencePage.markdown).toContain(
      "The retained original opens as a fallback",
    );
    if (fixture.endsWith(".pptx")) {
      expect(evidencePage.markdown).toContain(
        "unconfirmed note, not visible slide text",
      );
    } else {
      expect(evidencePage.markdown).toContain(
        "12 visits, excluding two unverified reports",
      );
    }
    expect(evidencePage.markdown).toContain("[Source page](../sources/");
    expect(evidencePage.markdown).toContain("[Retained original](../sources/");
    expect(semantic.info.source_id).toBe(imported.info.source_id);
  }
  expect(readFileSync(docx)).toEqual(docxBytes);
  expect(readFileSync(pptx)).toEqual(pptxBytes);
}, 30_000);

it("keeps damaged Office originals inspectable and recovers an interrupted Office semantic claim without losing extraction coverage", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-office-recovery-"));
  const fixtures = join(
    process.cwd(),
    "src-tauri/tests/fixtures/office/source",
  );
  const source = join(fixtures, "field-visit.docx");
  const originalBytes = readFileSync(source);
  const damaged = join(workspace, "damaged.docx");
  writeFileSync(damaged, originalBytes.subarray(0, 64));
  const call = <T>(
    collection: string,
    operation: string,
    ...args: string[]
  ): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  const collection = join(workspace, "collection");
  const broken = call<SourcePage>(collection, "import", damaged, "picker");
  expect(broken.info.extraction).toBe("invalid_container");
  expect(broken.info.extraction_coverage).toEqual(
    expect.arrayContaining([
      expect.objectContaining({ scope: "main_document", status: "failed" }),
    ]),
  );
  expect(broken.body).toContain("Text is unavailable");
  expect(
    readFileSync(call<string>(collection, "original", broken.info.source_id)),
  ).toEqual(originalBytes.subarray(0, 64));

  const interruptedCollection = join(workspace, "interrupted-collection");
  const office = call<SourcePage>(
    interruptedCollection,
    "import",
    source,
    "picker",
  );
  const claimed = call<{ source_id: string; source_text: string }[]>(
    interruptedCollection,
    "claim",
  );
  expect(claimed).toHaveLength(1);
  expect(claimed[0].source_id).toBe(office.info.source_id);
  expect(claimed[0].source_text).toContain(
    "[DOCX table 1 row 2; channel=table]",
  );
  const recovered = call<SourcePage>(
    interruptedCollection,
    "recover-open",
    office.info.source_id,
  );
  expect(recovered.info.semantic_state).toBe("pending");
  expect(recovered.info.semantic_error).toContain("interrupted");
  expect(recovered.info.extraction_coverage).toEqual(
    office.info.extraction_coverage,
  );
  expect(recovered.body).toContain(
    "12 visits, excluding two unverified reports.",
  );
  expect(
    readFileSync(
      call<string>(interruptedCollection, "original", office.info.source_id),
    ),
  ).toEqual(originalBytes);
}, 30_000);

it("explores imported typed paths with keyboard and pointer and returns from intermediate stops and evidence", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-path-app-"));
  const collection = join(workspace, "collection");
  const source = join(workspace, "field-note.txt");
  writeFileSync(
    source,
    "Maya observed V17. V17 occurred at Riverside, uncertainly. Riverside is self-linked. Riverside Park is an unrelated place.",
  );
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  let imported: SourcePage | undefined;
  let original: string | undefined;
  const api: GardenApi = {
    chooseRepositoryDirectory: async () => null,
    importRepository: async () => {
      throw new Error("Fixture supplies a local file");
    },
    chooseFile: async () => source,
    importSource: async (path) => {
      imported = call<SourcePage>("path-recorded-import", path);
      return imported;
    },
    importUrl: async () => {
      throw new Error("No URL in fixed graph");
    },
    listUrlAcquisitions: async () => [],
    listSources: async (offset) => call("list", String(offset)),
    searchPages: async (request) => call("search", JSON.stringify(request)),
    queryPages: async () => ({
      results: [],
      graph_revision: "revision-1",
      next_cursor: null,
      complete: true,
      work_units: 0,
      diagnostics: [],
    }),
    cancelQuery: async () => {},
    pathGraphRevision: async () => call("path-revision"),
    explorePaths: async (request) => call("paths", JSON.stringify(request)),
    explorePathDetails: async (request) =>
      call("path-details", JSON.stringify(request)),
    openSource: async (id) => call("open", id),
    openKnowledgePage: async (id) => call("knowledge", id),
    openOriginal: async (id) => {
      original = call("original", id);
    },
    openOriginalAsset: async (id, asset) => {
      original = call("original-asset", id, asset);
    },
    openOriginalVersion: async (id, version, asset) => {
      original = call("original-version", id, version, asset);
    },
    onDrop: async () => () => {},
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Add source" }));
  await user.click(await screen.findByRole("link", { name: "Maya" }));
  (
    await screen.findByRole("button", { name: "Explore relationships" })
  ).focus();
  await user.keyboard("{Enter}");
  expect(
    await screen.findByRole("button", { name: "Open path stop V17" }),
  ).toBeTruthy();
  expect(
    screen.queryByRole("button", { name: "Open path stop Riverside" }),
  ).toBeNull();
  const hops = screen.getByRole("spinbutton", {
    name: "Maximum relationship hops",
  });
  await user.clear(hops);
  await user.type(hops, "2");
  await user.keyboard("{Enter}");
  await screen.findByRole("button", { name: "Open path stop Riverside" });
  expect(
    screen.queryByRole("button", { name: "Open path stop Riverside Park" }),
  ).toBeNull();
  await user.click(
    screen.getByRole("button", { name: "Inspect path (2 steps)" }),
  );
  expect(
    screen.getByText(/V17 — observed by → Maya.*against the stored arrow/),
  ).toBeTruthy();
  expect(
    screen.getByText(/V17 — occurred at → Riverside.*uncertain location/),
  ).toBeTruthy();
  expect(screen.getAllByText(/source lines 1–1/).length).toBeGreaterThan(0);
  const stop = screen
    .getAllByRole("button", { name: "Open path endpoint V17" })
    .at(-1)!;
  stop.focus();
  await user.keyboard("{Enter}");
  expect(await screen.findByRole("article", { name: "V17" })).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(document.activeElement?.textContent).toBe("Open path endpoint V17");
  const support = screen
    .getAllByRole("button", { name: "Read supporting source" })
    .at(-1)!;
  support.focus();
  await user.keyboard("{Enter}");
  expect(
    await screen.findByRole("article", { name: "field-note" }),
  ).toBeTruthy();
  expect(root.querySelector("mark")?.textContent).toBe(
    "V17 occurred at Riverside",
  );
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(document.activeElement?.textContent).toBe("Read supporting source");
  await user.click(
    screen.getAllByRole("button", { name: "Open supporting original" }).at(-1)!,
  );
  expect(readFileSync(original!, "utf8")).toContain(
    "V17 occurred at Riverside, uncertainly",
  );
  await user.click(screen.getByRole("button", { name: "Search" }));
  const words = screen.getByRole("searchbox", { name: "Words or title" });
  await user.type(words, "Riverside Park");
  await user.keyboard("{Enter}");
  await user.click(
    await screen.findByRole("button", { name: "Riverside Park" }),
  );
  expect(
    await screen.findByRole("article", { name: "Riverside Park" }),
  ).toBeTruthy();
  await user.click(screen.getByRole("button", { name: "Back" }));
  await screen.findByRole("button", { name: "Riverside Park" });
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(
    await screen.findByRole("spinbutton", {
      name: "Maximum relationship hops",
    }),
  ).toHaveProperty("value", "2");
  expect(document.activeElement).toBe(
    screen.getByRole("button", { name: "Search" }),
  );
  expect(imported?.info.semantic_state).toBe("complete");
});

it("uses the mounted Boolean builder with the real native collection and retains connecting uncertainty, originals and Back scope", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-boolean-test-"));
  const collection = join(workspace, "collection");
  const source = join(workspace, "field-notes.txt");
  writeFileSync(
    source,
    readFileSync(
      join(process.cwd(), "src-tauri/tests/fixtures/queries/field-notes.txt"),
    ),
  );
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  const imported = call<SourcePage>("boolean-recorded-import", source);
  let openedOriginal: string | null = null;
  const api: GardenApi = {
    chooseRepositoryDirectory: async () => null,
    importRepository: async () => {
      throw new Error("Fixture supplies a local file");
    },
    chooseFile: async () => source,
    importSource: async () => imported,
    importUrl: async () => {
      throw new Error("Fixture supplies a local source");
    },
    listUrlAcquisitions: async () => [],
    listSources: async (offset) => call("list", String(offset)),
    searchPages: async (request) => call("search", JSON.stringify(request)),
    queryPages: async (request) => call("query-pages", JSON.stringify(request)),
    cancelQuery: async (cursor) => {
      call("cancel-query", cursor);
    },
    pathGraphRevision: async () => call("path-revision"),
    explorePaths: async (request) => call("paths", JSON.stringify(request)),
    explorePathDetails: async (request) =>
      call("path-details", JSON.stringify(request)),
    openSource: async (id) => call("open", id),
    openKnowledgePage: async (id) => call("knowledge", id),
    openOriginal: async (id) => {
      openedOriginal = call("original", id);
    },
    openOriginalVersion: async (id, version, asset) => {
      openedOriginal = call("original-version", id, version, asset);
    },
    openOriginalAsset: async (id, asset) => {
      openedOriginal = call("original-asset", id, asset);
    },
    onDrop: async () => () => {},
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Add source" }));
  await user.click(await screen.findByRole("link", { name: "Maya" }));
  await user.click(
    await screen.findByRole("button", { name: "Build Boolean query" }),
  );
  await user.type(screen.getByLabelText("Relationship type"), "observed_by");
  await user.selectOptions(
    screen.getByLabelText("Hop direction"),
    "against_arrow",
  );
  await user.click(screen.getByRole("button", { name: "Add hop" }));
  await user.type(
    screen.getAllByLabelText("Relationship type")[1],
    "occurred_at",
  );
  await user.selectOptions(
    screen.getByLabelText("Constraint scope"),
    "intermediate",
  );
  await user.type(screen.getAllByLabelText("Event date from")[0], "2024-05-17");
  await user.type(screen.getAllByLabelText("Event date to")[0], "2024-05-17");
  await user.click(screen.getByRole("button", { name: "Run query" }));
  expect(
    await screen.findByRole("button", { name: "Open query result Riverside" }),
  ).toBeTruthy();
  expect(
    screen.queryByRole("button", { name: "Open query result Paris" }),
  ).toBeNull();
  expect(screen.getByText("1 matching pages · complete.")).toBeTruthy();
  await user.click(
    screen.getByRole("button", {
      name: "Inspect supporting path 1 for Riverside",
    }),
  );
  expect(
    await screen.findByText(
      "V17 occurred at Riverside with location uncertainty",
    ),
  ).toBeTruthy();
  expect(
    screen.getByText(/V17 → occurred_at → Riverside.*location uncertainty/),
  ).toBeTruthy();
  await user.click(
    screen.getAllByRole("button", { name: "Open supporting original" })[0],
  );
  expect(openedOriginal).not.toBeNull();
  expect(readFileSync(openedOriginal!, "utf8")).toContain(
    "Maya observed V17 on 2024-05-17",
  );
  await user.click(
    screen.getByRole("button", { name: "Open query result Riverside" }),
  );
  await screen.findByRole("heading", { name: "Riverside" });
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(
    await screen.findByRole("button", { name: "Open query result Riverside" }),
  ).toBe(document.activeElement);
  expect(screen.getByLabelText("Visible Boolean query").textContent).toContain(
    "2024-05-17",
  );
});

it("navigates verified pages after external moves and discloses retained duplicate saves", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-edit-test-"));
  const collection = join(workspace, "collection");
  const source = join(workspace, "notes.txt");
  writeFileSync(
    source,
    "Maya observed V17. V17 occurred at Riverside, uncertainly. Riverside is self-linked. Riverside Park is an unrelated place.",
  );
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 10_000,
      }),
    );
  const imported = call<SourcePage>("path-recorded-import", source);
  const event = imported.knowledge_pages.find((p) => p.title === "V17")!;
  mkdirSync(join(collection, "pages/Owner folder"), { recursive: true });
  const renamed = join(collection, "pages/Owner folder/Renamed observation.md");
  const generatedBytes = readFileSync(join(collection, event.path), "utf8");
  renameSync(join(collection, event.path), renamed);
  const api: GardenApi = {
    chooseFile: async () => source,
    chooseRepositoryDirectory: async () => null,
    importSource: async () => call("open", imported.info.source_id),
    importRepository: async () => {
      throw new Error("Unused fixture action");
    },
    importUrl: async () => {
      throw new Error("Unused fixture action");
    },
    listUrlAcquisitions: async () => [],
    listSources: async (offset) => call("list", String(offset)),
    searchPages: async (request) => call("search", JSON.stringify(request)),
    queryPages: async () => {
      throw new Error("Unused fixture action");
    },
    cancelQuery: async () => {},
    pathGraphRevision: async () => call("path-revision"),
    explorePaths: async (request) => call("paths", JSON.stringify(request)),
    explorePathDetails: async (request) =>
      call("path-details", JSON.stringify(request)),
    openSource: async (id) => call("open", id),
    openKnowledgePage: async (id) => call("knowledge", id),
    openOriginal: async () => {},
    openOriginalAsset: async () => {},
    openOriginalVersion: async () => {},
    collectionStatus: async () => call("collection-status"),
    resolvePageLink: async (id, href) => call("resolve-link", id, href),
    onDrop: async () => () => {},
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(screen.getByRole("button", { name: "Add source" }));
  await user.click(await screen.findByRole("link", { name: "V17" }));
  expect(await screen.findByRole("article", { name: "V17" })).toBeTruthy();
  const link = screen.getAllByRole("link", { name: "Riverside" })[0];
  await user.click(link);
  expect(
    await screen.findByRole("article", { name: "Riverside" }),
  ).toBeTruthy();
  expect(readFileSync(renamed, "utf8")).toBe(generatedBytes);
  dispose();
  copyFileSync(renamed, join(collection, "pages/Duplicate.md"));
  dispose = await mountReader(root, api);
  expect(
    (await screen.findAllByText(/Markdown could not be read/)).length,
  ).toBeGreaterThan(0);
  const status = call<{ diagnostics: { paths: string[] }[] }>(
    "collection-status",
  );
  expect(
    status.diagnostics.some((item) =>
      item.paths.includes("pages/Duplicate.md"),
    ),
  ).toBe(true);
  expect(call<KnowledgePage>("knowledge", event.page_id).page_id).toBe(
    event.page_id,
  );
  expect(readFileSync(join(collection, "pages/Duplicate.md"), "utf8")).toBe(
    generatedBytes,
  );
});

it("browses a native collection group, reads its source and restores the canvas with Back", async () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-groups-test-"));
  const collection = join(workspace, "collection");
  const input = join(workspace, "Ungrouped.txt");
  writeFileSync(input, "A source awaiting semantic organization.");
  const call = <T>(operation: string, ...args: string[]): T =>
    JSON.parse(
      execFileSync(driver, [collection, operation, ...args], {
        encoding: "utf8",
        timeout: 30000,
      }),
    );
  call("import", input, "picker");
  const unsupported = async (): Promise<never> => {
    throw new Error("Outside this collection fixture");
  };
  const api: GardenApi = {
    collectionGroups: async (request) =>
      call("collection-groups", JSON.stringify(request)),
    collectionMembers: async (request) =>
      call("collection-members", JSON.stringify(request)),
    chooseFile: async () => null,
    importSource: unsupported,
    listSources: async (offset) => call("list", String(offset)),
    openSource: async (id) => call("open", id),
    openKnowledgePage: async (id) => call("knowledge", id),
    openOriginal: unsupported,
    openOriginalVersion: unsupported,
    openOriginalAsset: unsupported,
    onDrop: async () => () => {},
    chooseRepositoryDirectory: async () => null,
    importRepository: unsupported,
    importUrl: unsupported,
    listUrlAcquisitions: async () => [],
    searchPages: unsupported,
    queryPages: unsupported,
    cancelQuery: unsupported,
    pathGraphRevision: unsupported,
    explorePaths: unsupported,
    explorePathDetails: unsupported,
  };
  const root = document.createElement("div");
  document.body.append(root);
  dispose = await mountReader(root, api);
  const user = userEvent.setup();
  await user.click(
    await screen.findByRole("button", {
      name: "Unclassified or processing · 1 items",
    }),
  );
  await screen.findByRole("button", { name: "Ungrouped" });
  await user.selectOptions(
    screen.getByRole("combobox", { name: "Collection presentation" }),
    "canvas",
  );
  await user.click(screen.getByRole("button", { name: "Ungrouped" }));
  await screen.findByRole("heading", { name: "Ungrouped" });
  await user.click(screen.getByRole("button", { name: "Back" }));
  expect(
    (
      screen.getByRole("combobox", {
        name: "Collection presentation",
      }) as HTMLSelectElement
    ).value,
  ).toBe("canvas");
  expect(
    screen
      .getByRole("button", { name: "Ungrouped" })
      .getAttribute("aria-pressed"),
  ).toBe("true");
});

it("resolves ordinary vault links and media without launching an editor", () => {
  workspace = mkdtempSync(join(tmpdir(), "knowledge-garden-markdown-"));
  const collection = join(workspace, "collection");
  const trip = join(workspace, "Trip.txt");
  writeFileSync(
    trip,
    "Maya observed V17. V17 occurred at Riverside. Riverside is self-linked. Riverside Park. 2024-05-17.",
  );
  function run(...args: string[]) {
    execFileSync(driver, [collection, ...args], {
      timeout: 30_000,
      stdio: ["ignore", "ignore", "pipe"],
    });
  }
  run("path-recorded-import", trip);
  const originals = [trip];
  for (const fixture of [
    "pdf/source/text-report.pdf",
    "office/source/field-visit.docx",
    "photos/river-no-date.png",
    "heldout-spoken-acts.wav",
    "video/river-title-card-silent.mp4",
  ]) {
    const path = join(process.cwd(), "src-tauri/tests/fixtures", fixture);
    run("import", path, "picker");
    originals.push(path);
  }
  const pages = join(collection, "pages");
  const sources = join(collection, "sources");
  const knowledge = readdirSync(pages)
    .filter((name) => name.endsWith(".md"))
    .map((name) => join(pages, name));
  const indexes = readdirSync(sources).map((name) =>
    join(sources, name, "index.md"),
  );
  expect(knowledge.length).toBeGreaterThan(1);
  expect(indexes).toHaveLength(originals.length);
  const linked = new Set<string>();
  const backlinks = new Map<string, Set<string>>();
  const titles = new Map<string, string>();
  for (const file of [...knowledge, ...indexes]) {
    const markdown = readFileSync(file, "utf8");
    const boundary = markdown.indexOf("\n---\n");
    expect(boundary).toBeGreaterThan(0);
    const properties = markdown.slice(0, boundary);
    expect(properties).toMatch(/^page_id: .+/m);
    expect(properties).toMatch(/^source_id: source-[a-f0-9]{64}$/m);
    const title = properties.match(/^title: (.+)$/m)?.[1];
    expect(title).toBeTruthy();
    titles.set(file, title!);
    marked.walkTokens(marked.lexer(markdown.slice(boundary + 5)), (token) => {
      if (token.type !== "link" && token.type !== "image") return;
      const path = decodeURIComponent(token.href.split(/[?#]/)[0]);
      if (!path) return;
      const target = resolve(dirname(file), path);
      expect(target.startsWith(collection + sep)).toBe(true);
      expect(statSync(target).isFile()).toBe(true);
      linked.add(target);
      const refs = backlinks.get(target) ?? new Set<string>();
      refs.add(file);
      backlinks.set(target, refs);
    });
  }
  const tripIndex = indexes.find((index) => titles.get(index) === "Trip")!;
  expect(tripIndex).toBeTruthy();
  expect(knowledge.map((page) => titles.get(page)).sort()).toEqual([
    "Maya",
    "Riverside",
    "Riverside Park",
    "V17",
  ]);
  for (const page of knowledge) {
    expect(backlinks.get(page)?.has(tripIndex)).toBe(true);
    expect(backlinks.get(tripIndex)?.has(page), titles.get(page)).toBe(true);
  }
  const assets = [...linked]
    .filter((file) => !file.endsWith(".md"))
    .map((file) => readFileSync(file));
  for (const path of originals) {
    const bytes = readFileSync(path);
    expect(assets.some((asset) => asset.equals(bytes))).toBe(true);
  }
}, 180_000);
