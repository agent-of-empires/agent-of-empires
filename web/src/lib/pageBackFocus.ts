import { focusHandoffRef } from "./focusHandoff";

/** Ref for a full page's Back. The app header draws one on a wide screen and the page another on a phone. */
export const pageBackRef = focusHandoffRef();

/** The Back a phone's full page draws itself, marked `data-page-back`. */
export const phonePageBack = () => document.querySelector<HTMLElement>("[data-page-back]");
