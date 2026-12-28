import { trapFocus } from './modal';

/**
 * Release notes in the update prompt (updater.ts). The notes come from the
 * update manifest (`latest.json` `notes`), which the release tooling fills
 * with the version's Highlights from CHANGELOG.md
 * (scripts/release-notes.py). The manifest itself is not signed, so the
 * text is rendered as plain text: every piece goes in through
 * `textContent`, and only a few markdown shapes (headings, `- ` bullets,
 * `**bold**`, `` `code` ``, `[label](url)` shown as its label) become
 * elements. No HTML from the notes is ever parsed.
 */

/** Longest notes text shown; the rest is cut at a line end with "…". */
export const MAX_NOTES_CHARS = 4000;

function isSpace(ch: string): boolean {
  return ch.trim() === '';
}

/** The marks and title of a heading line, read in one pass from each end. */
function parseHeading(line: string): [string, string, string] | null {
  let i = 0;
  while (i < line.length && line[i] === '#') i++;
  if (i === 0 || i > 6 || i === line.length || !isSpace(line[i])) return null;
  const marks = line.slice(0, i);
  while (i < line.length && isSpace(line[i])) i++;
  let end = line.length;
  while (end > i && isSpace(line[end - 1])) end--;
  while (end > i && line[end - 1] === '#') end--;
  while (end > i && isSpace(line[end - 1])) end--;
  const title = line.slice(i, end);
  for (let j = 0; j < title.length; j++) {
    const c = title.charCodeAt(j);
    if (c === 10 || c === 13 || c === 0x2028 || c === 0x2029) return null;
  }
  return [line, marks, title];
}

/**
 * The part of `notes` the prompt shows: the Highlights section (up to the
 * next heading of the same or a higher level, so its "Before you update"
 * line is kept) when the notes have one, else all of it. Older manifests
 * carry the full notes and no Highlights heading. Trimmed and capped at
 * {@link MAX_NOTES_CHARS}.
 */
export function highlightsFromNotes(notes: string | null | undefined): string {
  if (!notes) return '';
  const lines = notes.replace(/\r\n?/g, '\n').split('\n');
  let start = -1;
  let level = 0;
  for (let i = 0; i < lines.length; i++) {
    const m = parseHeading(lines[i]);
    if (m && m[2].toLowerCase() === 'highlights') {
      start = i + 1;
      level = m[1].length;
      break;
    }
  }
  let picked = lines;
  if (start >= 0) {
    let end = lines.length;
    for (let i = start; i < lines.length; i++) {
      const m = parseHeading(lines[i]);
      if (m && m[1].length <= level) {
        end = i;
        break;
      }
    }
    picked = lines.slice(start, end);
  }
  return capText(picked.join('\n').trim(), MAX_NOTES_CHARS);
}

function capText(text: string, max: number): string {
  if (text.length <= max) return text;
  const cut = text.lastIndexOf('\n', max);
  return `${text.slice(0, cut > 0 ? cut : max).trimEnd()}\n…`;
}

/** Append `text` to `parent` with `**bold**`, `` `code` `` and links as text. */
function appendInline(parent: HTMLElement, text: string): void {
  // [label](url) → label: the link target is not shown or followed.
  const plain = text.replace(/\[([^\]]*)\]\([^)]*\)/g, '$1');
  const parts = plain.split(/(\*\*[^*]+\*\*|`[^`]+`)/);
  for (const part of parts) {
    if (!part) continue;
    if (part.length > 4 && part.startsWith('**') && part.endsWith('**')) {
      const b = document.createElement('strong');
      b.textContent = part.slice(2, -2);
      parent.appendChild(b);
    } else if (part.length > 2 && part.startsWith('`') && part.endsWith('`')) {
      const c = document.createElement('code');
      c.textContent = part.slice(1, -1);
      parent.appendChild(c);
    } else {
      parent.appendChild(document.createTextNode(part));
    }
  }
}

/** Render notes text (see {@link highlightsFromNotes}) into `into`. */
export function renderNotes(text: string, into: HTMLElement): void {
  into.replaceChildren();
  let list: HTMLUListElement | null = null;
  let item: HTMLLIElement | null = null;
  let para: HTMLParagraphElement | null = null;
  const endBlocks = () => {
    list = null;
    item = null;
    para = null;
  };
  for (const raw of text.split('\n')) {
    const line = raw.trimEnd();
    if (!line.trim()) {
      endBlocks();
      continue;
    }
    const heading = parseHeading(line);
    if (heading) {
      endBlocks();
      const h = document.createElement('p');
      h.className = 'update-notes-heading';
      appendInline(h, heading[2]);
      into.appendChild(h);
      continue;
    }
    const bullet = /^\s*[-*+]\s+(.*)$/.exec(line);
    if (bullet) {
      para = null;
      if (!list) {
        list = document.createElement('ul');
        into.appendChild(list);
      }
      item = document.createElement('li');
      appendInline(item, bullet[1]);
      list.appendChild(item);
      continue;
    }
    if (item && /^\s+/.test(line)) {
      // A continuation line of the bullet above.
      appendInline(item, ` ${line.trim()}`);
      continue;
    }
    list = null;
    item = null;
    if (!para) {
      para = document.createElement('p');
      into.appendChild(para);
    } else {
      para.appendChild(document.createTextNode(' '));
    }
    appendInline(para, line.trim());
  }
}

export interface NotesAction {
  label: string;
  primary?: boolean;
  onClick: () => void;
}

export interface UpdateNotesOptions {
  version: string;
  /** Manifest notes; only the Highlights part is shown. */
  notes: string | null;
  /** The version's GitHub release page ("Full release notes"). */
  releaseUrl: string;
  /** Opens a URL in the system browser. */
  openUrl: (url: string) => void;
  /** Buttons after the notes (Install & Restart, Download, Later…). Each
   *  closes the dialog before it runs. */
  actions: NotesAction[];
}

export interface UpdateNotesHandle {
  close(): void;
}

/** The "SparkDown X is available" dialog with the version's highlights. */
export function showUpdateNotes(opts: UpdateNotesOptions): UpdateNotesHandle {
  document.querySelector('.update-notes-overlay')?.remove();
  const overlay = document.createElement('div');
  overlay.className = 'settings-overlay update-notes-overlay';
  const dialog = document.createElement('div');
  dialog.className = 'settings-dialog update-notes';
  dialog.setAttribute('role', 'dialog');
  dialog.setAttribute('aria-modal', 'true');
  dialog.tabIndex = -1;

  const title = document.createElement('h2');
  title.className = 'update-notes-title';
  title.id = 'update-notes-title';
  title.textContent = `SparkDown ${opts.version} is available`;
  dialog.setAttribute('aria-labelledby', title.id);

  const body = document.createElement('div');
  body.className = 'update-notes-body';
  body.id = 'update-notes-body';
  // Scrollable region: reachable by keyboard so it can be scrolled.
  body.tabIndex = 0;
  const text = highlightsFromNotes(opts.notes);
  if (text) {
    renderNotes(text, body);
  } else {
    const p = document.createElement('p');
    p.textContent = 'This release has no summary. See the full release notes.';
    body.appendChild(p);
  }
  dialog.setAttribute('aria-describedby', body.id);

  // A button with link semantics, not an <a href>: with an href, a
  // middle-click or the context menu's "Open Link" would load the page
  // inside the app instead of the browser. Enter and Space still work.
  const link = document.createElement('button');
  link.type = 'button';
  link.className = 'update-notes-link';
  link.setAttribute('role', 'link');
  link.title = opts.releaseUrl;
  link.textContent = 'Full release notes';
  link.addEventListener('click', () => opts.openUrl(opts.releaseUrl));

  const actions = document.createElement('div');
  actions.className = 'mcp-prompt-actions update-notes-actions';
  let modal: ReturnType<typeof trapFocus> | null = null;
  let open = true;
  const close = () => {
    if (!open) return;
    open = false;
    dialog.removeEventListener('keydown', onKey);
    overlay.remove();
    modal?.release();
  };
  let primary: HTMLButtonElement | null = null;
  for (const a of opts.actions) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = a.primary ? 'settings-btn settings-btn--primary' : 'settings-btn';
    btn.textContent = a.label;
    btn.addEventListener('click', () => {
      close();
      a.onClick();
    });
    actions.appendChild(btn);
    if (a.primary) primary = btn;
  }
  function onKey(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      close();
    }
  }
  dialog.addEventListener('keydown', onKey);
  // Focus rings only after keyboard use: WebKitGTK also matched
  // :focus-visible on the link once the window got its focus back from
  // the browser the link had opened with a mouse click.
  const markInput = (how: 'keyboard' | 'pointer') => () => {
    dialog.dataset.input = how;
  };
  dialog.addEventListener('keydown', markInput('keyboard'), true);
  dialog.addEventListener('pointerdown', markInput('pointer'), true);
  dialog.addEventListener('mousedown', markInput('pointer'), true);
  overlay.addEventListener('mousedown', (e) => {
    if (e.target === overlay) close();
  });

  dialog.append(title, body, link, actions);
  overlay.appendChild(dialog);
  document.body.appendChild(overlay);
  modal = trapFocus(dialog);
  (primary ?? dialog).focus();
  return { close };
}
