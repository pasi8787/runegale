import type { I18nKey } from "./keys";

type Catalog = Record<string, unknown>;

export type I18nParams = Record<string, string | number>;

// Globbed from the same en/*.json source scripts/gen-keys.mjs scans, so a new
// namespace file can never leave t() silently echoing keys that exist only in
// the generated union.
const catalogModules = import.meta.glob("./en/*.json", {
  eager: true,
  import: "default",
});

const catalogs: Record<string, Catalog> = Object.fromEntries(
  Object.entries(catalogModules).map(([path, catalog]) => [
    path.slice("./en/".length).replace(/\.json$/, ""),
    catalog as Catalog,
  ]),
);

// A key missing from its own namespace is retried here before giving up.
const FALLBACK_NAMESPACES = ["common"];

function interpolate(
  text: string,
  params: I18nParams | undefined,
): string {
  if (params === undefined) return text;
  return text.replace(/\{(\w+)\}/g, (placeholder, name: string) =>
    Object.hasOwn(params, name) ? String(params[name]) : placeholder,
  );
}

// A non-string leaf (a JSON shape gen-keys.mjs rejects) resolves as missing
// so t() keeps its never-blank contract instead of stringifying junk.
function catalogText(
  catalog: Catalog | undefined,
  leaf: string,
): string | undefined {
  const value = catalog?.[leaf];
  return typeof value === "string" ? value : undefined;
}

const warnedMissingKeys = new Set<string>();

function warnMissingKey(key: string): void {
  if (!import.meta.env.DEV || warnedMissingKeys.has(key)) return;
  warnedMissingKeys.add(key);
  console.warn(key);
}

export function t(
  key: I18nKey | `errors.${string}`,
  params?: I18nParams,
): string {
  const separator = key.indexOf(".");
  const namespace = separator === -1 ? "" : key.slice(0, separator);
  const leaf = separator === -1 ? key : key.slice(separator + 1);

  let text = catalogText(catalogs[namespace], leaf);
  if (text === undefined) {
    for (const fallback of FALLBACK_NAMESPACES) {
      text = catalogText(catalogs[fallback], leaf);
      if (text !== undefined) break;
    }
  }
  if (text === undefined) {
    warnMissingKey(key);
    return key;
  }

  const resolved = interpolate(text, params);
  // Never blank: an empty resolution is treated as missing, key name shown.
  if (resolved.trim() === "") {
    warnMissingKey(key);
    return key;
  }
  return resolved;
}
