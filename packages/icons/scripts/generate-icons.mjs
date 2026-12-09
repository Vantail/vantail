/**
 * Generate the `@vantail/icons` catalogue from the installed `lucide` package.
 *
 * Source of truth: `dist/esm/icons/*.mjs` inside the installed `lucide`
 * dependency. Each file is one canonical icon: the filename is the kebab-case
 * name (`folder-open`) and the file declares `const FolderOpen = [...]` with
 * `export { FolderOpen as default }`.
 *
 * Files are authoritative because the package root also re-exports deprecated
 * aliases (`Home`, `AlertTriangle`, …) which have no files of their own and
 * must stay out of the registry.
 *
 * With one exception: a name `@vantail/icons` has already published is never
 * dropped. Lucide renames icons and keeps the old name only as one of those
 * aliases, so on its own an upgrade would silently break every application
 * that used the old name. `shipped-names.json` lists every published name;
 * any of them that is no longer a file but still an alias is kept, pointing
 * at the renamed icon, and listed in `renamedIcons`. A published name that
 * Lucide drops altogether stops the generator. New canonical names are added
 * to `shipped-names.json` here, so the list keeps itself current.
 *
 * No network access: everything is read from `node_modules`. Deterministic:
 * entries are sorted, formatting is fixed, files are only rewritten when the
 * content changed.
 *
 * Usage:
 *   pnpm --filter @vantail/icons run generate
 * Regenerate after every `lucide` upgrade, then run the test suite.
 */

import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const lucidePkg = require.resolve("lucide/package.json");
const lucideDir = dirname(lucidePkg);
const lucideVersion = require("lucide/package.json").version;
const iconsDir = join(lucideDir, "dist", "esm", "icons");

const REQUIRED = ["house", "settings", "folder-open", "arrow-left"];
const MIN_ICONS = 1000;

const files = readdirSync(iconsDir)
  .filter((file) => file.endsWith(".mjs"))
  .sort();

const entries = [];
for (const file of files) {
  const kebab = file.slice(0, -".mjs".length);
  const src = readFileSync(join(iconsDir, file), "utf8");
  const declared = src.match(/^const ([A-Za-z0-9]+) = /m)?.[1];
  const exported = src.match(/export \{ ([A-Za-z0-9]+) as default \}/)?.[1];
  if (!declared || declared !== exported) {
    throw new Error(`[generate-icons] Cannot parse canonical export in ${file}`);
  }
  entries.push({ kebab, pascal: declared });
}

// The parsed names must all be real array exports of the installed package.
const lucide = await import("lucide");
for (const { kebab, pascal } of entries) {
  if (!Array.isArray(lucide[pascal])) {
    throw new Error(
      `[generate-icons] ${pascal} (from ${kebab}.mjs) is not an icon export of lucide@${lucideVersion}`,
    );
  }
}

entries.sort((a, b) => (a.kebab < b.kebab ? -1 : a.kebab > b.kebab ? 1 : 0));

const kebabs = new Set(entries.map((entry) => entry.kebab));
const pascals = new Set(entries.map((entry) => entry.pascal));
if (entries.length < MIN_ICONS) {
  throw new Error(`[generate-icons] Only ${entries.length} icons found, expected at least ${MIN_ICONS}`);
}
if (kebabs.size !== entries.length || pascals.size !== entries.length) {
  throw new Error("[generate-icons] Duplicate icon names detected");
}
for (const name of REQUIRED) {
  if (!kebabs.has(name)) {
    throw new Error(`[generate-icons] Required icon "${name}" missing from lucide@${lucideVersion}`);
  }
}

// Published names Lucide has renamed: kept, pointing at the new artwork.
// Lucide's aliases are the same array object as the icon they stand for, so
// the renamed icon is found by identity rather than by parsing re-exports.
const pkgDir = join(dirname(fileURLToPath(import.meta.url)), "..");
const shippedPath = join(pkgDir, "shipped-names.json");
const shipped = JSON.parse(readFileSync(shippedPath, "utf8"));
const canonicalByNode = new Map(entries.map((entry) => [lucide[entry.pascal], entry]));
const toPascal = (kebab) =>
  kebab
    .split("-")
    .map((part) => part[0].toUpperCase() + part.slice(1))
    .join("");

const renamed = [];
const gone = [];
for (const kebab of shipped.names) {
  if (kebabs.has(kebab)) continue;
  const pascal = toPascal(kebab);
  const target = Array.isArray(lucide[pascal]) ? canonicalByNode.get(lucide[pascal]) : undefined;
  if (target) renamed.push({ kebab, pascal, target });
  else gone.push(kebab);
}
if (gone.length > 0) {
  throw new Error(
    `[generate-icons] lucide@${lucideVersion} no longer has these published icons, ` +
      `not even as a deprecated alias: ${gone.join(", ")}. Removing a name breaks ` +
      `applications that use it; decide that on purpose, then take it out of shipped-names.json.`,
  );
}
for (const { pascal } of renamed) {
  if (pascals.has(pascal)) {
    throw new Error(`[generate-icons] Renamed icon ${pascal} collides with a current icon of the same name`);
  }
}
renamed.sort((a, b) => (a.kebab < b.kebab ? -1 : a.kebab > b.kebab ? 1 : 0));

/** Every name the registry answers to: current icons, then renamed ones. */
const allNames = [...entries.map((entry) => entry.kebab), ...renamed.map((entry) => entry.kebab)].sort();
const pascalOfName = new Map([
  ...entries.map((entry) => [entry.kebab, entry.pascal]),
  ...renamed.map((entry) => [entry.kebab, entry.target.pascal]),
]);

const pascalSorted = [...entries].sort((a, b) => (a.pascal < b.pascal ? -1 : a.pascal > b.pascal ? 1 : 0));
const importList = pascalSorted.map((entry) => `  ${entry.pascal},`).join("\n");
const nodeImportList = pascalSorted.map((entry) => `  ${entry.pascal} as ${entry.pascal}Node,`).join("\n");
const nodeOf = (pascal) => `${pascal}Node`;

const header = (what) => `/**
 * ${what}
 *
 * GENERATED from lucide@${lucideVersion} — do not edit by hand.
 * Regenerate with: pnpm --filter @vantail/icons run generate
 * Source of truth: dist/esm/icons/*.mjs in the installed lucide package
 * (filenames are canonical kebab-case names; files declare the artwork).
 */
`;

const registry =
  header("Canonical icon registry: kebab-case name to Lucide artwork.") +
  `import {\n${importList}\n} from "lucide";\n` +
  `import type { IconNode } from "lucide";\n` +
  `\n` +
  `/**\n` +
  ` * Every name the registry answers to: each current Lucide icon, plus each\n` +
  ` * name an earlier release published that Lucide has since renamed (see\n` +
  ` * \`renamedIcons\`).\n` +
  ` */\n` +
  `export type IconName =\n` +
  allNames.map((name) => `  | "${name}"`).join("\n") +
  `;\n` +
  `\n` +
  // Renamed names point at the current entry, not at the artwork import:
  // every import is then used exactly once, which lets the bundler inline
  // the artwork into this object. Referencing an import twice makes it keep
  // the icons as separate declarations - about 5 kB more gzipped.
  `const current = {\n` +
  entries.map((entry) => `  "${entry.kebab}": ${entry.pascal},`).join("\n") +
  `\n};\n` +
  `\n` +
  `export const icons: Record<IconName, IconNode> = {\n` +
  `  ...current,\n` +
  renamed.map((entry) => `  "${entry.kebab}": current["${entry.target.kebab}"],`).join("\n") +
  `\n};\n` +
  `\n` +
  `/**\n` +
  ` * Names Lucide has renamed, mapped to the current name. The old names keep\n` +
  ` * working and draw the same icon; prefer the new ones in new code.\n` +
  ` */\n` +
  `export const renamedIcons = {\n` +
  renamed.map((entry) => `  "${entry.kebab}": "${entry.target.kebab}",`).join("\n") +
  `\n} as const satisfies Partial<Record<IconName, IconName>>;\n` +
  `\n` +
  `/** Every current name, sorted — for galleries and dynamic demos. Renamed names are left out. */\n` +
  `export const iconNames: readonly IconName[] = [\n` +
  entries.map((entry) => `  "${entry.kebab}",`).join("\n") +
  `\n];\n` +
  `\n` +
  `/** Narrow an unknown string to a known icon name. */\n` +
  `export function isIconName(value: unknown): value is IconName {\n` +
  `  return typeof value === "string" && Object.hasOwn(icons, value);\n` +
  `}\n`;

const statics =
  header("Tree-shakeable React components — one per canonical icon.") +
  `import {\n${nodeImportList}\n} from "lucide";\n` +
  `import type { ReactElement } from "react";\n` +
  `import { baseReactIcon, type BaseIconProps } from "./react-base.js";\n` +
  `\n` +
  entries
    .map(
      (entry) =>
        `export function ${entry.pascal}(props: BaseIconProps): ReactElement {\n` +
        `  return baseReactIcon(${nodeOf(entry.pascal)}, "${entry.kebab}", true, props);\n` +
        `}`,
    )
    .join("\n\n") +
  renamed
    .map(
      (entry) =>
        `\n\n/** @deprecated Renamed by Lucide: use \`${entry.target.pascal}\` (\`${entry.target.kebab}\`). Draws the same icon. */\n` +
        `export function ${entry.pascal}(props: BaseIconProps): ReactElement {\n` +
        `  return baseReactIcon(${nodeOf(entry.target.pascal)}, "${entry.kebab}", true, props);\n` +
        `}`,
    )
    .join("") +
  `\n`;

const shippedNext = {
  ...shipped,
  names: [...new Set([...shipped.names, ...kebabs])].sort(),
};

const targets = [
  ["src/icons.generated.ts", registry],
  ["src/react.generated.ts", statics],
  ["shipped-names.json", `${JSON.stringify(shippedNext, null, 2)}\n`],
];

for (const [filename, content] of targets) {
  const path = join(pkgDir, filename);
  let current = null;
  try {
    current = readFileSync(path, "utf8");
  } catch {
    // First generation: file does not exist yet.
  }
  if (current === content) {
    console.log(`[generate-icons] ${filename}: unchanged (${entries.length} icons + ${renamed.length} renamed, lucide@${lucideVersion})`);
  } else {
    writeFileSync(path, content);
    console.log(`[generate-icons] ${filename}: wrote ${entries.length} icons + ${renamed.length} renamed from lucide@${lucideVersion}`);
  }
}
