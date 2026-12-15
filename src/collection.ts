import type {
  GardenApi,
  CollectionAxis,
  CollectionGroup,
  CollectionGroups,
  CollectionItem,
  CollectionMembers,
} from "./api";
export interface CollectionViewState {
  axis: CollectionAxis;
  query: string;
  draftQuery: string;
  offset: number;
  presentation: "reading" | "research" | "canvas";
  result: CollectionGroups | null;
  expanded: Record<
    string,
    { group: CollectionGroup; offset: number; members: CollectionMembers }
  >;
  selected: CollectionItem | null;
}
export function newCollectionView(): CollectionViewState {
  return {
    axis: "topic",
    query: "",
    draftQuery: "",
    offset: 0,
    presentation: "reading",
    result: null,
    expanded: {},
    selected: null,
  };
}
const node = <K extends keyof HTMLElementTagNameMap>(tag: K, text?: string) => {
  const value = document.createElement(tag);
  if (text !== undefined) value.textContent = text;
  return value;
};

/** Only current bounded group/member windows live here; page content loads on selection. */
export function renderCollection(
  host: HTMLElement,
  api: Pick<GardenApi, "collectionGroups" | "collectionMembers">,
  state: CollectionViewState,
  read: (item: CollectionItem) => void,
  report: (error: unknown) => void,
) {
  const panel = node("section");
  panel.setAttribute("aria-label", "Collection overview");
  host.replaceChildren(panel);
  let generation = 0;
  let scope = JSON.stringify([state.axis, state.query, state.offset]);
  let sequence = 0;
  const waiting = new Set<string>();
  const requests = new Map<string, number>();
  const wanted = new Map(
    Object.values(state.expanded).map((value) => [
      value.group.group_id,
      { group: value.group, offset: value.offset },
    ]),
  );
  const memberId = (group: CollectionGroup, item: CollectionItem) =>
    JSON.stringify([group.group_id, item.page_id]);
  const openers = new Map<string, string>();
  function collapse(groupId: string) {
    requests.delete(groupId);
    waiting.delete(groupId);
    wanted.delete(groupId);
    delete state.expanded[groupId];
    draw(
      openers.get(groupId) ??
        panel.querySelector<HTMLElement>(
          `[data-open-scope="${CSS.escape(groupId)}"]`,
        )?.dataset.focusId,
    );
    openers.delete(groupId);
  }
  async function groups(offset: number) {
    const nextScope = JSON.stringify([state.axis, state.query, offset]);
    const scopeChanged = nextScope !== scope;
    if (scopeChanged) {
      scope = nextScope;
      requests.clear();
      waiting.clear();
      wanted.clear();
      openers.clear();
    }
    const current = ++generation;
    try {
      const result = await api.collectionGroups!({
        axis: state.axis,
        query: state.query,
        offset,
      });
      if (!panel.isConnected || current !== generation) return false;
      const unchanged =
        state.result?.revision === result.revision &&
        state.offset === offset &&
        JSON.stringify(state.result.groups) === JSON.stringify(result.groups);
      if (unchanged && !scopeChanged) return true;
      const priorRevision = state.result?.revision;
      const reopen =
        !scopeChanged && state.offset === offset ? [...wanted.values()] : [];
      requests.clear();
      waiting.clear();
      wanted.clear();
      state.expanded = {};
      state.offset = offset;
      state.result = result;
      const focusId =
        document.activeElement instanceof HTMLElement
          ? document.activeElement.dataset.focusId
          : null;
      const paging =
        focusId === "collection-previous" || focusId === "collection-next";
      draw(
        scopeChanged && paging && result.groups.length
          ? `collection-group-${result.groups[0].group_id}`
          : undefined,
      );
      await Promise.all(
        reopen.map((previous) =>
          members(
            result.groups.find((g) => g.group_id === previous.group.group_id) ??
              previous.group,
            result.revision === priorRevision ? previous.offset : 0,
          ),
        ),
      );
      return true;
    } catch (error) {
      if (panel.isConnected && current === generation) report(error);
      return false;
    }
  }
  async function members(group: CollectionGroup, offset = 0) {
    if (waiting.has(group.group_id)) return;
    waiting.add(group.group_id);
    wanted.set(group.group_id, { group, offset });
    const token = ++sequence;
    requests.set(group.group_id, token);
    const requestScope = scope;
    const current = () =>
      panel.isConnected &&
      requestScope === scope &&
      requests.get(group.group_id) === token &&
      wanted.has(group.group_id);
    const revision = state.result?.revision ?? null;
    try {
      const result = await api.collectionMembers!({
        group_id: group.group_id,
        offset,
        revision,
      });
      if (!current()) return;
      if (result.changed) {
        waiting.delete(group.group_id);
        await groups(state.offset);
        if (current()) await members(group, 0);
        return;
      }
      state.expanded[group.group_id] = { group, offset, members: result };
      // A response can arrive after the reader has moved elsewhere.
      const active = document.activeElement;
      const id = group.group_id;
      let destination: string | undefined;
      if (active instanceof HTMLElement && panel.contains(active)) {
        if (active.dataset.pageGroup === id && result.items.length) {
          destination = memberId(group, result.items[0]);
        } else if (active.dataset.openScope === id) {
          destination = `collection-close-${id}`;
        }
      }
      draw(destination);
    } catch (error) {
      if (current()) report(error);
    } finally {
      if (requests.get(group.group_id) === token)
        waiting.delete(group.group_id);
    }
  }
  const open = (item: CollectionItem) => {
    state.selected = item;
    read(item);
  };
  function button(text: string, action: () => void, id: string) {
    const value = node("button", text);
    value.type = "button";
    value.dataset.focusId = id;
    value.addEventListener("click", action);
    return value;
  }
  function draw(destination?: string) {
    if (!panel.isConnected) return;
    const scroll = host.scrollTop;
    const active = document.activeElement;
    const focus =
      active instanceof HTMLElement && panel.contains(active)
        ? active.dataset.focusId
        : undefined;
    panel.className = `collection-overview collection-${state.presentation}`;
    panel.replaceChildren(
      node("h1", "Collection"),
      node(
        "p",
        "Topics organize current knowledge subjects and supported tags. Shared source support groups material without asserting a new relationship. Unclassified material remains available.",
      ),
    );
    const controls = node("form");
    const axisLabel = node("label", "Group by ");
    const axis = node("select");
    axis.setAttribute("aria-label", "Group collection by");
    axis.dataset.focusId = "collection-axis";
    for (const [value, label] of [
      ["topic", "Topic"],
      ["person", "Person"],
      ["place", "Place"],
      ["date", "Event date"],
      ["format", "Source format"],
    ]) {
      const option = node("option", label);
      option.value = value;
      axis.append(option);
    }
    axis.value = state.axis;
    axis.addEventListener("change", () => {
      state.axis = axis.value as CollectionAxis;
      state.expanded = {};
      void groups(0);
    });
    axisLabel.append(axis);
    const filterLabel = node("label", "Filter groups ");
    const filter = node("input");
    filter.type = "search";
    filter.value = state.draftQuery;
    filter.addEventListener("input", () => {
      state.draftQuery = filter.value;
    });
    filter.dataset.focusId = "collection-filter";
    filterLabel.append(filter);
    controls.addEventListener("submit", (event) => {
      event.preventDefault();
      state.query = filter.value;
      state.expanded = {};
      void groups(0);
    });
    const submit = node("button", "Apply group filter");
    submit.type = "submit";
    submit.dataset.focusId = "collection-apply-filter";
    const modeLabel = node("label", "Presentation ");
    const mode = node("select");
    mode.setAttribute("aria-label", "Collection presentation");
    mode.dataset.focusId = "collection-presentation";
    for (const value of ["reading", "research", "canvas"]) {
      const option = node("option", value[0].toUpperCase() + value.slice(1));
      option.value = value;
      mode.append(option);
    }
    mode.value = state.presentation;
    mode.addEventListener("change", () => {
      state.draftQuery = filter.value;
      state.presentation = mode.value as CollectionViewState["presentation"];
      draw();
    });
    modeLabel.append(mode);
    controls.append(
      axisLabel,
      filterLabel,
      submit,
      modeLabel,
      button(
        "Refresh collection",
        () => {
          void groups(state.offset);
        },
        "collection-refresh",
      ),
    );
    panel.append(controls);
    if (state.selected) {
      const selected = state.selected;
      const box = node("aside");
      box.setAttribute("aria-label", "Selected collection item");
      box.append(
        button(
          `Read selected: ${selected.title}`,
          () => open(selected),
          "collection-selected",
        ),
        node(
          "p",
          `${selected.kind} · ${selected.processing_status}. Selection remains available when outside this group window.`,
        ),
      );
      panel.append(box);
    }
    if (!state.result) {
      panel.append(node("p", "Loading collection groups…"));
      return;
    }
    if (state.presentation === "canvas") drawCanvas();
    const list = node("section");
    list.setAttribute("aria-label", "Structured collection groups");
    list.className = "collection-groups";
    for (const group of state.result.groups) {
      const entry = node("section");
      const expanded = state.expanded[group.group_id];
      const toggle = button(
        `${group.label} · ${group.members} items`,
        () => {
          if (state.expanded[group.group_id]) {
            collapse(group.group_id);
          } else {
            void members(group);
          }
        },
        `collection-group-${group.group_id}`,
      );
      toggle.setAttribute("aria-expanded", String(!!expanded));
      entry.append(toggle);
      if (expanded) {
        const items = node("ul");
        for (const item of expanded.members.items) {
          const row = node("li");
          const choice = button(
            item.title,
            () => open(item),
            memberId(group, item),
          );
          choice.setAttribute(
            "aria-pressed",
            String(item.page_id === state.selected?.page_id),
          );
          row.append(
            choice,
            node(
              "span",
              ` · ${item.kind} · ${item.format} · ${item.processing_status}`,
            ),
          );
          if (item.page_type === "source") {
            const id = `source:${item.source_id}`;
            const opener = `collection-neighborhood-${memberId(group, item)}`;
            const expand = button(
              "Expand source neighborhood",
              () => {
                openers.set(id, opener);
                void members({ group_id: id, label: item.title, members: 0 });
              },
              opener,
            );
            expand.dataset.openScope = id;
            expand.setAttribute(
              "aria-label",
              `Expand source neighborhood for ${item.title}`,
            );
            expand.setAttribute("aria-expanded", String(!!state.expanded[id]));
            row.append(expand);
          }
          items.append(row);
        }
        entry.append(items);
        appendMemberPages(
          entry,
          expanded.group,
          expanded.offset,
          expanded.members,
        );
      }
      list.append(entry);
    }
    panel.append(list);
    for (const expanded of Object.values(state.expanded).filter(
      (value) =>
        value.group.group_id.startsWith("source:") ||
        !state.result?.groups.some((g) => g.group_id === value.group.group_id),
    )) {
      const neighborhood = node("section");
      neighborhood.setAttribute(
        "aria-label",
        `Expanded scope: ${expanded.group.label}`,
      );
      const close = button(
        "Collapse expanded scope",
        () => collapse(expanded.group.group_id),
        `collection-close-${expanded.group.group_id}`,
      );
      close.setAttribute(
        "aria-label",
        `Collapse expanded scope for ${expanded.group.label}`,
      );
      neighborhood.append(
        node("h2", expanded.group.label),
        close,
        node(
          "p",
          expanded.group.group_id.startsWith("source:")
            ? "Pages supported by this retained source; open each page for its evidence and qualifications."
            : "Saved expanded scope outside this group page; membership is evaluated against current knowledge.",
        ),
      );
      for (const item of expanded.members.items)
        neighborhood.append(
          button(item.title, () => open(item), memberId(expanded.group, item)),
        );
      appendMemberPages(
        neighborhood,
        expanded.group,
        expanded.offset,
        expanded.members,
      );
      panel.append(neighborhood);
    }
    const pagination = node("nav");
    pagination.setAttribute("aria-label", "Collection group pages");
    pagination.append(
      node(
        "span",
        state.result.groups.length
          ? `${state.offset + 1}–${state.offset + state.result.groups.length} groups`
          : "0 groups",
      ),
    );
    if (state.offset > 0)
      pagination.append(
        button(
          "Previous groups",
          () => {
            void groups(Math.max(0, state.offset - 50));
          },
          "collection-previous",
        ),
      );
    if (state.result.next_offset !== null)
      pagination.append(
        button(
          "Next groups",
          () => {
            void groups(state.result!.next_offset!);
          },
          "collection-next",
        ),
      );
    panel.append(pagination);
    if (!state.result.groups.length)
      panel.append(
        node(
          "p",
          "No matching groups. Change the filter or use Sources to reach the collection.",
        ),
      );
    host.scrollTop = scroll;
    const find = (id: string) =>
      panel.querySelector<HTMLElement>(`[data-focus-id="${CSS.escape(id)}"]`);
    const target = destination && find(destination);
    if (target) target.focus();
    else if (focus) {
      const control = find(focus) ?? axis;
      control.focus({ preventScroll: true });
      if (control === filter && active instanceof HTMLInputElement) {
        filter.setSelectionRange(
          active.selectionStart,
          active.selectionEnd,
          active.selectionDirection ?? "none",
        );
      }
    }
  }
  function appendMemberPages(
    container: HTMLElement,
    group: CollectionGroup,
    offset: number,
    result: CollectionMembers,
  ) {
    const page = (label: string, direction: string, next: number) => {
      const control = button(
        `${label} members of ${group.label}`,
        () => {
          void members(group, next);
        },
        `collection-members-${direction}-${group.group_id}`,
      );
      control.dataset.pageGroup = group.group_id;
      container.append(control);
    };
    if (offset > 0) page("Previous", "prev", Math.max(0, offset - 50));
    if (result.next_offset !== null) page("More", "next", result.next_offset);
  }
  function drawCanvas() {
    const figure = node("figure");
    figure.className = "collection-canvas";
    figure.append(
      node(
        "figcaption",
        "Bounded canvas window. Use the equivalent structured groups below to expand, continue and read every item. Lines indicate group membership, not a stronger relationship.",
      ),
    );
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute(
      "viewBox",
      `0 0 900 ${Math.max(160, Math.ceil(state.result!.groups.length / 5) * 90)}`,
    );
    svg.setAttribute("aria-hidden", "true");
    state.result!.groups.forEach((group, index) => {
      const x = (index % 5) * 180 + 8,
        y = Math.floor(index / 5) * 90 + 8;
      const cell = document.createElementNS(svg.namespaceURI, "g");
      const rect = document.createElementNS(svg.namespaceURI, "rect");
      rect.setAttribute("x", String(x));
      rect.setAttribute("y", String(y));
      rect.setAttribute("width", "165");
      rect.setAttribute("height", "65");
      rect.setAttribute("rx", "10");
      rect.setAttribute(
        "fill",
        state.expanded[group.group_id] ? "#d9e6da" : "#f1eee6",
      );
      rect.setAttribute("stroke", "#355844");
      const label = document.createElementNS(svg.namespaceURI, "text");
      label.setAttribute("x", String(x + 10));
      label.setAttribute("y", String(y + 28));
      label.textContent =
        group.label.length > 19 ? group.label.slice(0, 18) + "…" : group.label;
      const title = document.createElementNS(svg.namespaceURI, "title");
      title.textContent = `${group.label} · ${group.members} items`;
      cell.append(title, rect, label);
      cell.addEventListener("click", () => {
        void members(group);
      });
      svg.append(cell);
    });
    figure.append(svg);
    const neighborhood = Object.values(state.expanded).at(-1);
    if (neighborhood) {
      figure.append(node("h2", `Neighborhood: ${neighborhood.group.label}`));
      const graph = document.createElementNS(svg.namespaceURI, "svg");
      graph.setAttribute(
        "viewBox",
        `0 0 900 ${100 + Math.ceil(neighborhood.members.items.length / 4) * 80}`,
      );
      graph.setAttribute("aria-hidden", "true");
      const center = document.createElementNS(svg.namespaceURI, "text");
      center.setAttribute("x", "450");
      center.setAttribute("y", "25");
      center.setAttribute("text-anchor", "middle");
      center.textContent = neighborhood.group.label;
      graph.append(center);
      neighborhood.members.items.forEach((item, index) => {
        const x = (index % 4) * 225 + 8,
          y = Math.floor(index / 4) * 80 + 80;
        const line = document.createElementNS(svg.namespaceURI, "line");
        line.setAttribute("x1", "450");
        line.setAttribute("y1", "35");
        line.setAttribute("x2", String(x + 100));
        line.setAttribute("y2", String(y));
        line.setAttribute("stroke", "#a2b2a5");
        line.setAttribute("stroke-dasharray", "3 3");
        graph.append(line);
        const cell = document.createElementNS(svg.namespaceURI, "g");
        const rect = document.createElementNS(svg.namespaceURI, "rect");
        rect.setAttribute("x", String(x));
        rect.setAttribute("y", String(y));
        rect.setAttribute("width", "207");
        rect.setAttribute("height", "54");
        rect.setAttribute("rx", "8");
        rect.setAttribute(
          "fill",
          item.page_id === state.selected?.page_id ? "#c3dbc8" : "#f1eee6",
        );
        rect.setAttribute("stroke", "#355844");
        const label = document.createElementNS(svg.namespaceURI, "text");
        label.setAttribute("x", String(x + 10));
        label.setAttribute("y", String(y + 30));
        label.textContent =
          item.title.length > 23 ? item.title.slice(0, 22) + "…" : item.title;
        const title = document.createElementNS(svg.namespaceURI, "title");
        title.textContent = item.title;
        cell.append(title, rect, label);
        cell.addEventListener("click", () => open(item));
        graph.append(cell);
      });
      figure.append(graph);
    }
    panel.append(figure);
  }
  draw();
  const ready = groups(state.offset);
  return { ready, refresh: () => groups(state.offset) };
}
