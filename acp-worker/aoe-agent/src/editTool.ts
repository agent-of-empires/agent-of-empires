/**
 * Exact-text replacement for the `Edit` tool.
 *
 * The adapter exposes Read, Write and Bash, so changing one line of an
 * existing file means rewriting the whole file through Write. A model that
 * only has whole-file writes edits less and burns its budget re-emitting
 * files it does not mean to change; an exact replacement keeps the change
 * proportional to the edit.
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module
 * scope.
 */

/** A refused replacement: the caller turns this into the tool's error. */
export class EditError extends Error {}

/** The edited file and how many occurrences changed. */
export interface EditResult {
  content: string;
  replacements: number;
}

/**
 * Replace `oldString` with `newString` in `content`.
 *
 * `oldString` must occur exactly once unless `replaceAll` is set, so a
 * replacement cannot silently land in the wrong place. An empty `oldString`
 * is refused: it would insert text between every character.
 */
export function applyEdit(
  content: string,
  oldString: string,
  newString: string,
  replaceAll = false,
): EditResult {
  if (oldString === "") {
    throw new EditError("old_string must not be empty");
  }
  if (oldString === newString) {
    throw new EditError("old_string and new_string are identical");
  }

  const occurrences = countOccurrences(content, oldString);
  if (occurrences === 0) {
    throw new EditError("old_string was not found in the file");
  }
  if (occurrences > 1 && !replaceAll) {
    throw new EditError(
      `old_string occurs ${occurrences} times; add more surrounding text or set replace_all`,
    );
  }

  const replaced = replaceAll
    ? content.split(oldString).join(newString)
    : content.replace(oldString, () => newString);
  return { content: replaced, replacements: replaceAll ? occurrences : 1 };
}

function countOccurrences(haystack: string, needle: string): number {
  let count = 0;
  let index = haystack.indexOf(needle);
  while (index !== -1) {
    count += 1;
    index = haystack.indexOf(needle, index + needle.length);
  }
  return count;
}
