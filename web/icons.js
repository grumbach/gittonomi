// Small 16px line/fill icons and the logo (a white branch on a rounded blue
// square, as in logo.svg), as SVG strings.

const P = {
  code: '<path d="M5.4 4.2 1.6 8l3.8 3.8M10.6 4.2 14.4 8l-3.8 3.8" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>',
  file: '<path d="M3.75 1.75h5.5l3 3v9.5h-8.5z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/><path d="M9.25 1.75v3h3" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>',
  folder: '<path d="M1.75 3.5c0-.55.45-1 1-1h3.6l1.5 1.6h5.4c.55 0 1 .45 1 1v7.4c0 .55-.45 1-1 1H2.75c-.55 0-1-.45-1-1z" fill="currentColor"/>',
  branch: '<circle cx="4.5" cy="3.25" r="1.6" fill="none" stroke="currentColor" stroke-width="1.4"/><circle cx="4.5" cy="12.75" r="1.6" fill="none" stroke="currentColor" stroke-width="1.4"/><circle cx="11.5" cy="5" r="1.6" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M4.5 4.85v6.3M11.5 6.6c0 2.6-2.2 3.3-5.6 4.7" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>',
  tag: '<path d="M1.75 2.6v4.3l6.6 6.6 5.2-5.2-6.6-6.6H2.6a.85.85 0 0 0-.85.9z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><circle cx="5" cy="5" r="1.1" fill="currentColor"/>',
  history: '<path d="M2.2 8a5.8 5.8 0 1 0 1.7-4.1" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><path d="M1.6 1.9v3h3" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M8 4.8V8l2.2 1.4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>',
  book: '<path d="M1.75 2.75h4.1c1.2 0 2.15.95 2.15 2.15v8.35c0-.9-.75-1.6-1.65-1.6H1.75zM14.25 2.75h-4.1C8.95 2.75 8 3.7 8 4.9v8.35c0-.9.75-1.6 1.65-1.6h4.6z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>',
  shield: '<path d="M8 1.5 2.5 3.4v4.2c0 3.2 2.3 5.6 5.5 6.9 3.2-1.3 5.5-3.7 5.5-6.9V3.4z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="m5.6 8 1.7 1.7 3.2-3.4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>',
  check: '<path d="m3 8.5 3.2 3.2L13 4.8" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>',
  x: '<path d="m4 4 8 8M12 4l-8 8" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>',
  copy: '<rect x="5.25" y="5.25" width="9" height="9" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M10.75 3.6V3.2c0-.8-.65-1.45-1.45-1.45H3.2c-.8 0-1.45.65-1.45 1.45v6.1c0 .8.65 1.45 1.45 1.45h.4" fill="none" stroke="currentColor" stroke-width="1.4"/>',
  caret: '<path d="m4.5 6.5 3.5 3.5 3.5-3.5z" fill="currentColor"/>',
  search: '<circle cx="7" cy="7" r="4.6" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="m10.5 10.5 3.7 3.7" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>',
  lock: '<rect x="3" y="7" width="10" height="7.25" rx="1.4" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M5.25 7V5.1a2.75 2.75 0 0 1 5.5 0V7" fill="none" stroke="currentColor" stroke-width="1.4"/>',
  repo: '<path d="M3.25 1.75h9v9.5h-8a1.25 1.25 0 0 0 0 2.5h1.5M3.25 1.75v11.2M12.25 11.25v3h-3" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" stroke-linecap="round"/><path d="M7 12.6v2.4l1-.7 1 .7v-2.4" fill="currentColor"/>',
  peers: '<circle cx="8" cy="8" r="1.6" fill="currentColor"/><path d="M5.2 5.2a4 4 0 0 0 0 5.6M10.8 5.2a4 4 0 0 1 0 5.6M3.1 3.1a7 7 0 0 0 0 9.8M12.9 3.1a7 7 0 0 1 0 9.8" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>',
  box: '<path d="M8 1.6 14 4.6v6.8L8 14.4 2 11.4V4.6z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M2.3 4.8 8 7.7l5.7-2.9M8 7.7v6.4" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>',
  pulse: '<path d="M1.5 8.5h3l1.8-4.7 3.4 8.4 1.8-3.7h3" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>',
  commit: '<circle cx="8" cy="8" r="2.6" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="M1 8h4.4M10.6 8H15" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>',
  dot: '<circle cx="8" cy="8" r="3.5" fill="currentColor"/>',
  download: '<path d="M8 2v8m0 0L4.8 6.8M8 10l3.2-3.2M2.5 12.5v1.25h11V12.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>',
  robot: '<rect x="2.5" y="5" width="11" height="8" rx="2" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M8 2.2V5M5.6 8.6v1.2M10.4 8.6v1.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><circle cx="8" cy="2" r=".9" fill="currentColor"/>',
  signout: '<path d="M6 2.25H3.25c-.55 0-1 .45-1 1v9.5c0 .55.45 1 1 1H6M10.5 11 13.5 8l-3-3M13.25 8h-7" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>',
  gear: '<path d="M8 5.6a2.4 2.4 0 1 0 0 4.8 2.4 2.4 0 0 0 0-4.8Z" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M8 1.5v1.6M8 12.9v1.6M1.5 8h1.6M12.9 8h1.6M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M3.4 12.6l1.1-1.1M11.5 4.5l1.1-1.1" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>',
  plus: '<path d="M8 2.75v10.5M2.75 8h10.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>',
};

export function icon(name, cls = '') {
  return `<svg class="ic${cls ? ` ${cls}` : ''}" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true">${P[name] || ''}</svg>`;
}

// The Gittonomi mark: a branch (white) on a rounded blue square.
export function logo(size = 32) {
  return `<svg class="logo" viewBox="0 0 32 32" width="${size}" height="${size}" aria-label="Gittonomi" role="img"><rect width="32" height="32" rx="8" fill="#2F81F7"/><path d="M11 8V24M21 10C21 16 11 14 11 20" stroke="#FFFFFF" stroke-width="2.4" stroke-linecap="round"/><circle cx="11" cy="8" r="3" fill="#FFFFFF"/><circle cx="11" cy="24" r="3" fill="#FFFFFF"/><circle cx="21" cy="10" r="3" fill="#FFFFFF"/></svg>`;
}
