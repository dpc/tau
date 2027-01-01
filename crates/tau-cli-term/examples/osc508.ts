// Optional Bombadil fork 1c28583c, OSC 508 draft 0.3.19.
// In the OSC 508 fork of github.com/antithesishq/bombadil (not upstream),
// build with cargo build -p bombadil-cli and put target/debug on PATH.
// cargo build -p dpc-tau-cli-term --example osc508
// env -u NO_COLOR TERM=xterm-256color TAU_OSC508=1 bombadil terminal test --columns 40 --rows 14 --exit-on-violation --time-limit 30s --quiescence-timeout-ms 60 --specification crates/tau-cli-term/examples/osc508.ts -- "$PWD"/target/debug/examples/osc508
// Inspect with `bombadil trace --screen --json FILE`; replay with --reproduce FILE.
import { always, eventually } from "@antithesishq/bombadil";
import {
  actions, Attributes, extract, type ActionTemplate, type State, type Style,
} from "@antithesishq/bombadil/terminal";

const labels = [":alpha", ":beta", ":zulu-long-command"];
const tab = "\t", esc = "\x1b", backspace = "\x7f";
const down = "\x1b[B", up = "\x1b[A";
const prefix = [":", tab, down, tab, 3, 40, up, esc, "b", tab, esc, backspace];

// Model only the generated inputs; never infer expected options from the tree.
let opened = false;
let filtered = false;
let selected = -1;
let step = 0;
let beforeResize = "";

function advance(key: string) {
  if (key === up) {
    selected = selected < 0 ? (filtered ? 0 : labels.length - 1) : selected - 1;
  } else if (key === tab || key === down) {
    selected = (selected + 1) % (filtered ? 1 : labels.length);
  } else {
    opened = key !== esc;
    selected = -1;
    if (opened) filtered = key === "b";
  }
}

function matches(style: Style, highlight: boolean, plain: boolean) {
  const fg = style.foregroundColor;
  const bg = style.backgroundColor;
  if (plain) return fg === "None" && bg === "None" && !style.attributes;
  return style.attributes === (highlight ? Attributes.Bold : 0)
    && typeof fg === "object" && "Palette" in fg && fg.Palette === (highlight ? 15 : 12)
    && (highlight ? typeof bg === "object" && "Palette" in bg && bg.Palette === 12 : bg === "None");
}

function check(state: State) {
  const { grid, semantics: tree, cursor } = state;
  if (!tree || tree.viewportTop !== cursor.position.row) return "anchor";
  const { columns, rows } = grid.size;
  if (rows !== 14 || (step <= 6 && columns !== (step === 5 ? 3 : 40)))
    return "fixture size";
  const expected = !opened ? [] : filtered ? [":beta"] : labels;
  // Physical prompt oracle for this ASCII fixture, including wrap and
  // the four-row cap at height 14. No semantic bounds needed for placement.
  const text = "> " + (expected[selected] ?? (!step ? "" : filtered ? ":b" : ":"));
  const caret = Math.floor(text.length / columns);
  const row = Math.min(caret, 3);
  if (!cursor.visible || cursor.position.row !== row ||
      cursor.position.column !== text.length % columns) return "caret";
  for (let y = 0; y <= row; y++) {
    const start = (caret - row + y) * columns;
    const line = caret > row && y === 0 ? "↕" : text.slice(start, start + columns);
    if (grid.rowText(y).trimEnd() !== line.trimEnd()) return `prompt row ${y}`;
  }

  const options = tree.nodes.filter(n => n.role === "option");
  const lists = tree.nodes.filter(n => n.role === "listbox");
  if (options.length !== expected.length || lists.length !== Number(opened))
    return "menu size";
  if (tree.focus !== (options[selected]?.id ?? tree.root)) return "focus";

  const plain = columns < 4;
  const budget = plain ? columns : columns - 4;
  for (const [i, option] of options.entries()) {
    const name = expected[i];
    const label = name.length <= budget ? name : name.slice(0, budget - 1) + "…";
    if (option.label !== label || option.selected !== (i === selected))
      return `expected ${label} selected=${i === selected}`;
    const [x, y, w, h] = option.bounds ?? [];
    if (x !== (plain ? 0 : 2) || y !== i + 1 || w !== label.length || h !== 1
        || x + w > columns || tree.viewportTop + y >= rows) return `bounds ${label}`;
    const cells = grid.row(row + 1 + i).slice(x, x + w);
    if (cells.map(c => c.contents).join("") !== label) return `text ${label}`;
    if (!cells.every(c => matches(c.style, i === selected, plain))) return `style ${label}`;
  }

  // Nothing else is drawn below this fixture's prompt and suggestions.
  for (let y = tree.viewportTop + 1 + expected.length; y < rows; y++) {
    if (grid.row(y).some(c => c.contents !== " " || !matches(c.style, false, true)))
      return `stale row ${y}`;
  }
  return "";
}

function snapshot({ grid, cursor }: State) {
  return JSON.stringify([cursor, Array.from({ length: grid.size.rows }, (_, y) => grid.row(y))]);
}

const frame = extract(state => {
  const action = state.lastAction;
  if (!state.semantics && !step && !(action && "TypeText" in action))
    return { ready: false, error: "", step, opened, filtered };
  if (action && "TypeText" in action) {
    advance(action.TypeText);
    step++;
  }
  // SIGWINCH can yield a reflowed grid and a prompt-only resync before
  // HighTerm refits the menu. Require convergence on the next quiet sample.
  if (action && "Resize" in action) return { ready: false, error: "", step: ++step, opened, filtered };

  let error = check(state);
  if (step === 4) beforeResize = snapshot(state);
  if (step === 6 && beforeResize !== snapshot(state)) error ||= "resize round trip";
  return { ready: true, error, step, opened, filtered };
});

export const valid = always(() => frame.current.error === "");
export const exercised = eventually(() => frame.current.ready &&
  frame.current.step >= prefix.length).within(8, "seconds");

export const navigate = actions(() => {
  const f = frame.current;
  if (!f.ready) return [{ Wait: {} }];
  const keys = f.opened ? [tab, up, down, esc] : [f.filtered ? backspace : "b"];
  // Width four has zero label budget, so no OSC option nodes.
  const choices = f.step < prefix.length ? [prefix[f.step]] : [...keys, 3, 5, 8, 12, 24, 40];
  return choices.map((k): ActionTemplate => typeof k === "string"
    ? { TypeText: { Regexp: k.replace("[", "\\[") } }
    : { Resize: { columns: [k, k], rows: [14, 14] } });
});
