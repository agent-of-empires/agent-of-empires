// The last sign-in that someone finished in this browser. All tabs share its login, so a tab that ends a sign-in nobody
// waits for has to know that another tab finished one.

import { newRandomId } from "./randomId";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

const KEY = "aoe-finished-sign-in";

export const finishedSignIn = (): string | null => safeGetItem(KEY);

export const markSignInFinished = (): void => void safeSetItem(KEY, newRandomId());

export const clearFinishedSignIn = (): void => void safeRemoveItem(KEY);
