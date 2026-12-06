// Class strings shared by the top bar controls (the bar is dark navy in light and dark themes).

/**
 * The hi-fi top bar is #0B1020 with #F2F4F8 text in both themes, so these use
 * fixed colours instead of theme tokens. The focus ring is the light-theme
 * dark-mode accent (#A4B0FF, 8:1 on the bar) because the light-theme focus
 * colour (#3D4FE0) would only reach 2.6:1 against navy (WCAG 1.4.11).
 */
export const TOP_BAR_FOCUS =
  'outline-none data-[focus-visible]:outline-2 data-[focus-visible]:-outline-offset-2 data-[focus-visible]:outline-[#a4b0ff] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[#a4b0ff]';

/** Square 48 px icon button or a wider labelled button, full bar height. */
export const TOP_BAR_BUTTON = `inline-flex h-12 cursor-pointer items-center gap-2 px-4 text-sm text-[#f2f4f8] motion-safe:transition-colors data-[hovered]:bg-[#192036] data-[pressed]:bg-[#192036] data-[open]:bg-[#192036] ${TOP_BAR_FOCUS}`;

export const TOP_BAR_ICON_BUTTON = `inline-flex size-12 cursor-pointer items-center justify-center text-[#f2f4f8] motion-safe:transition-colors data-[hovered]:bg-[#192036] data-[pressed]:bg-[#192036] data-[open]:bg-[#192036] ${TOP_BAR_FOCUS}`;

export const TOP_BAR_DIVIDER = 'border-l border-[#2a3350]';
