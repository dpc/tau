// Bombadil fork 1c28583c, OSC 508 draft 0.3.19 (not a CI dependency).
// cargo build -p dpc-tau-cli-term --example osc508
// env -u NO_COLOR TERM=xterm-256color TAU_OSC508=1 bombadil terminal test --exit-on-violation --time-limit 6s --quiescence-timeout-ms 20 --specification crates/tau-cli-term/examples/osc508.ts -- "$PWD"/target/debug/examples/osc508
import { eventually } from "@antithesishq/bombadil";
import { actions, Attributes, cellsForNode, extract } from "@antithesishq/bombadil/terminal";

const selection = extract((state) => {
  const tree = state.semantics;
  if (!tree) return null;
  const options = tree.nodes.filter((node) => node.role === "option");
  if (!options.length) return "open";
  if (options.length !== 2 || !tree.nodes.some((node) => node.role === "listbox"))
    return null;

  for (const option of options) {
    const rows = cellsForNode(state, option);
    const cells = rows[0];
    if (rows.length !== 1 || !cells || cells.length > 6 ||
        cells.map((cell) => cell.contents).join("") !== option.label)
      return null;
    if (option.selected !== (tree.focus === option.id)) return null;

    // tau-dpc: bold bright white on bright blue; plain blue otherwise.
    for (const { style } of cells) {
      const fg = style.foregroundColor;
      const bg = style.backgroundColor;
      if (Attributes.has(style, Attributes.Bold) !== option.selected ||
          typeof fg !== "object" || !("Palette" in fg) ||
          fg.Palette !== (option.selected ? 15 : 12)) return null;
      if (option.selected
          ? typeof bg !== "object" || !("Palette" in bg) || bg.Palette !== 12
          : bg !== "None") return null;
    }
  }
  return options.find((node) => node.selected)?.label ?? "next";
});

export const first = eventually(() => selection.current === ":alpha").within(3, "seconds");
export const moved = eventually(() => selection.current === ":beta").within(3, "seconds");
export const navigate = actions(() =>
  selection.current === null || selection.current === ":beta"
    ? [{ Wait: {} }]
    : [{ TypeText: { Regexp: selection.current === "open" ? ":" : "\t" } }],
);
