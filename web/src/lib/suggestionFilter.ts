import type { SuggestionGroup, SuggestionItem, SuggestionsSnapshot } from "./types";

/** Retain membership on captured items too (e.g. a pending hook review or Undo). */
export function withMemberGroups(snapshot: SuggestionsSnapshot): SuggestionsSnapshot {
  const members = new Map<string, Map<string, SuggestionGroup>>();
  for (const provider of snapshot.providers) {
    if (!provider.groups?.length) continue;
    const groups = new Map<string, SuggestionGroup>();
    for (const group of provider.groups) {
      for (const id of group.member_ids) groups.set(id, group);
    }
    members.set(provider.id, groups);
  }
  if (!members.size) return snapshot;
  const items = snapshot.items.map((item) => {
    const memberGroup = members.get(item.provider_id)?.get(item.id);
    return memberGroup ? { ...item, memberGroup, memberProfile: snapshot.profile } : item;
  });
  return { ...snapshot, items };
}

/** Older daemons reject extra request fields. Only grouped rows need the new one. */
export function memberArgs(
  item: Pick<SuggestionItem, "provider_id" | "id" | "memberGroup" | "trigger" | "memberProfile">,
): [string, string, string?, string?] {
  return item.memberGroup ? [item.provider_id, item.id, item.trigger, item.memberProfile] : [item.provider_id, item.id];
}

export interface SuggestionCard {
  anchor: SuggestionItem;
  others: SuggestionItem[];
  key: string;
}

/** Filter first. The first visible member reserves the slot, not necessarily the anchor. */
export function suggestionCards(items: SuggestionItem[]): SuggestionCard[] {
  const visible = new Map<SuggestionGroup, Map<string, SuggestionItem>>();
  for (const item of items) {
    const group = item.memberGroup;
    if (!group) continue;
    const members = visible.get(group) ?? new Map<string, SuggestionItem>();
    members.set(item.id, item);
    visible.set(group, members);
  }
  const cards: SuggestionCard[] = [];
  for (const item of items) {
    const group = item.memberGroup;
    if (!group) {
      cards.push({ anchor: item, others: [], key: JSON.stringify([item.provider_id, item.id]) });
      continue;
    }
    const members = visible.get(group);
    if (!members) continue;
    visible.delete(group);
    const anchor = group.anchor_order.map((id) => members.get(id)).find((m) => m !== undefined) ?? item;
    const others = group.member_ids
      .map((id) => members.get(id))
      .filter((m): m is SuggestionItem => !!m && m !== anchor);
    // Expanding a card survives a rerank but not a split or a change of membership.
    const key = JSON.stringify([item.memberProfile, item.provider_id, [...group.member_ids].sort()]);
    cards.push({ anchor, others, key });
  }
  return cards;
}

/** A selected chip: every key under an org, or one exact key. */
export type KeyChip = { org: string } | { key: string };

export interface KeyChipGroup {
  /** The part before the first `/`, or null for keys without one. */
  org: string | null;
  count: number;
  keys: { key: string; label: string; count: number }[];
}

/** Chips from the items' `mapping_key`s, grouped by the part before `/`, sorted by name. */
export function keyChipGroups(items: SuggestionItem[]): KeyChipGroup[] {
  // Keyed by `org/`, or by the whole key when it has no org, so the two never collide.
  const groups = new Map<string, KeyChipGroup>();
  for (const item of items) {
    const key = item.mapping_key;
    if (!key) continue;
    const slash = key.indexOf("/");
    const org = slash > 0 ? key.slice(0, slash) : null;
    const name = org === null ? key : `${org}/`;
    const group = groups.get(name) ?? { org, count: 0, keys: [] };
    group.count += 1;
    const entry = group.keys.find((k) => k.key === key);
    if (entry) entry.count += 1;
    else group.keys.push({ key, label: org === null ? key : key.slice(slash + 1), count: 1 });
    groups.set(name, group);
  }
  return [...groups.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([, g]) => ({ ...g, keys: g.keys.sort((a, b) => a.label.localeCompare(b.label)) }));
}

export const chipId = (chip: KeyChip) => ("org" in chip ? `org:${chip.org}` : `key:${chip.key}`);

function matchesChip(key: string, chip: KeyChip) {
  return "org" in chip ? key.startsWith(`${chip.org}/`) : key === chip.key;
}

function matchesQuery(item: SuggestionItem, query: string) {
  return [item.title, item.source_ref, item.reason, item.mapping_key ?? ""].some((field) =>
    field.toLowerCase().includes(query),
  );
}

/** Items matching the search (case-insensitive) and any selected chip; no chips selects all. */
export function filterSuggestions(items: SuggestionItem[], query: string, chips: KeyChip[]): SuggestionItem[] {
  const q = query.trim().toLowerCase();
  return items.filter(
    (item) =>
      (q === "" || matchesQuery(item, q)) &&
      (chips.length === 0 || (item.mapping_key != null && chips.some((c) => matchesChip(item.mapping_key!, c)))),
  );
}
