import { type ComponentProps, type ReactNode } from "react";
import { useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { useSidebarCompact } from "../../lib/sidebarCompact";
import type { ListRow } from "../../lib/sidebarReorder";
import { SessionRow } from "./SessionRow";
import type { DragHandleProps } from "./types";

const liftClass = (isDragging: boolean) =>
  "transition-shadow duration-150 " + (isDragging ? "ring-2 ring-inset ring-brand-500 shadow-lg" : "");

/** A session row that is its own drag handle: a tap navigates, a press-and-hold reorders. A child row is indented by
 *  `depth` on the node that moves, so its indent and guide line travel with it while rows slide. */
export function SortableSessionRow({
  rowKey,
  dragDisabled,
  depth = 0,
  parentKey,
  rows,
  ...props
}: Omit<ComponentProps<typeof SessionRow>, "indented" | "rowKey"> & {
  rowKey?: string;
  dragDisabled?: boolean;
  /** Levels below a parent row; 0 for a top-level row. */
  depth?: number;
  /** `key` of the parent row; a drop moves a child only among the rows that share it. */
  parentKey?: string;
  /** The rows on screen in this list, in order, so a drop is read where it was made. */
  rows?: readonly ListRow[];
}) {
  const dragOff = !!props.readOnly || !!dragDisabled;
  const { listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: rowKey ?? props.workspace.id,
    disabled: dragOff,
    data: { type: "workspace", workspaceId: props.workspace.id, parentKey, rows },
  });
  // The compact rail is 88px wide: a narrow step keeps the glyph of a deep child inside it.
  const step = useSidebarCompact() ? 4 : 18;
  return (
    // Only `listeners`: dnd-kit's `attributes` would add a second focusable button role.
    <div
      ref={setNodeRef}
      data-depth={depth || undefined}
      style={{
        transform: CSS.Transform.toString(transform),
        transition,
        touchAction: "manipulation",
        zIndex: isDragging ? 10 : "auto",
        position: "relative",
        ...(depth > 0 && { marginLeft: `${Math.min(depth, 4) * step}px` }),
      }}
      {...(dragOff ? {} : listeners)}
      aria-roledescription={dragOff ? undefined : "Press and hold to reorder"}
      className={liftClass(isDragging) + (depth > 0 ? " border-l border-surface-700" : "")}
    >
      <SessionRow rowKey={rowKey ?? props.workspace.id} {...props} indented />
    </div>
  );
}

/** Sortable wrapper around a whole group block (header plus rows) so it moves as a unit. A Group header carries
 *  its path; a Repository header none. */
export function SortableGroupBlock({
  groupId,
  groupPath,
  repoId,
  disabled,
  children,
}: {
  groupId: string;
  groupPath?: string;
  /** The Repository a nested Group header sits in. */
  repoId?: string;
  disabled: boolean;
  children: (handle: DragHandleProps) => ReactNode;
}) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: groupId,
    disabled,
    data: groupPath === undefined ? { type: "group" } : { type: "sessionGroup", groupPath, repoId },
  });
  return (
    <div
      ref={setNodeRef}
      style={{
        transform: CSS.Transform.toString(transform),
        transition,
        position: "relative",
        zIndex: isDragging ? 20 : "auto",
      }}
      className={liftClass(isDragging)}
    >
      {children({ setActivatorNodeRef, attributes, listeners })}
    </div>
  );
}
