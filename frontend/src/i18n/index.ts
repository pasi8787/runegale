import type { I18nKey } from "./keys";

type Catalog = Record<string, string>;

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

export function t(key: I18nKey | (string & {}), params?: I18nParams): string {
  const separator = key.indexOf(".");
  const namespace = separator === -1 ? "" : key.slice(0, separator);
  const leaf = separator === -1 ? key : key.slice(separator + 1);

  let text = catalogs[namespace]?.[leaf];
  if (text === undefined) {
    for (const fallback of FALLBACK_NAMESPACES) {
      text = catalogs[fallback]?.[leaf];
      if (text !== undefined) break;
    }
  }
  if (text === undefined) return key;

  const resolved = interpolate(text, params);
  // Never blank: an empty resolution is treated as missing, key name shown.
  return resolved.trim() === "" ? key : resolved;
}