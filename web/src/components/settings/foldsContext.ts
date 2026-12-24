import { createContext, useContext, type ReactNode } from "react";

export type FoldKind = "advanced" | "terminal";

/** What one block puts in the page's folds: the labels of its rows there, where the block sits on the page, and the
 *  fold a settings search is opening for one of them. */
export interface FoldEntry {
  marker: HTMLElement;
  advanced: string[];
  terminal: string[];
  target: FoldKind | null;
}

export interface Folds {
  register: (id: string, entry: FoldEntry | null) => void;
  /** The element a block portals its rows of `kind` into; null while that fold is shut. */
  host: (kind: FoldKind, id: string) => HTMLElement | null;
  /** Terminal app rows on the page. One stays open in its own block, with its tag. */
  terminalRows: number;
  /** A SettingsFoldsOutlet takes the folds from the page's end while it is mounted. */
  claimOutlet: (claimed: boolean) => void;
  outletClaimed: boolean;
  renderFolds: () => ReactNode;
}

export const FoldsContext = createContext<Folds | null>(null);

export function useSettingsFolds(): Folds {
  const folds = useContext(FoldsContext);
  if (!folds) throw new Error("SchemaSection renders inside SettingsFolds");
  return folds;
}
