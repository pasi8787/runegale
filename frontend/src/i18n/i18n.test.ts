import { readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { describe, expect, it } from "vitest";
import { t } from "./index";
import { I18N_KEYS } from "./keys";

const i18nDir = dirname(fileURLToPath(import.meta.url));
const srcDir = dirname(i18nDir);

interface Violation {
  file: string;
  text: string;
}

const COPY_LIKE = /\p{L}{2,}/u;

// Structure and test hooks rather than user-visible copy, so their string
// values are legitimate (class names, element types, ARIA roles, data-* ids).
const NON_COPY_ATTRIBUTES = new Set([
  "className",
  "class",
  "id",
  "key",
  "name",
  "type",
  "role",
  "lang",
  "dir",
  "htmlFor",
]);

// Structural exceptions for hoisted (non-JSX) string constants: i18n keys
// handed to t() (namespace.leaf shape), file globs/paths, and
// identifier-shaped slugs (test ids, element ids) are plumbing, not copy.
const HOISTED_PLUMBING_PATTERNS = [
  /^[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)+$/,
  /[*\\/]/,
  /^[A-Za-z][A-Za-z0-9]*(?:[-_][A-Za-z0-9]+)*$/,
];

interface Range {
  start: number;
  end: number;
}

function contains(ranges: Range[], start: number, end: number): boolean {
  return ranges.some((range) => start >= range.start && end <= range.end);
}

function isHoistedDeclarationLiteral(node: ts.Node): boolean {
  const parent = node.parent;
  if (parent === undefined) return false;
  if (ts.isVariableDeclaration(parent)) return parent.initializer === node;
  if (ts.isTemplateExpression(parent)) {
    const grandparent = parent.parent;
    return (
      grandparent !== undefined &&
      ts.isVariableDeclaration(grandparent) &&
      grandparent.initializer === parent
    );
  }
  return false;
}

function scanForHardcodedJsxStrings(files: string[]): Violation[] {
  const violations: Violation[] = [];
  for (const file of files) {
    const source = ts.createSourceFile(
      file,
      readFileSync(file, "utf8"),
      ts.ScriptTarget.Latest,
      true,
      ts.ScriptKind.TSX,
    );

    const translationCalls: Range[] = [];
    const expressionContainers: Range[] = [];
    const attributeInitialisers: Array<Range & { structural: boolean }> = [];

    const collectContexts = (node: ts.Node) => {
      if (
        ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "t"
      ) {
        translationCalls.push({ start: node.getStart(source), end: node.end });
      } else if (ts.isJsxExpression(node)) {
        expressionContainers.push({
          start: node.getStart(source),
          end: node.end,
        });
      } else if (ts.isJsxAttribute(node) && node.initializer !== undefined) {
        const name = node.name.getText(source);
        attributeInitialisers.push({
          start: node.initializer.getStart(source),
          end: node.initializer.end,
          structural: name.startsWith("data-") || NON_COPY_ATTRIBUTES.has(name),
        });
      }
      node.forEachChild(collectContexts);
    };
    collectContexts(source);

    const visit = (node: ts.Node) => {
      let text: string | undefined;
      if (ts.isJsxText(node)) {
        text = node.getText(source).trim();
      } else if (
        ts.isStringLiteral(node) ||
        ts.isNoSubstitutionTemplateLiteral(node) ||
        ts.isTemplateHead(node) ||
        ts.isTemplateMiddle(node) ||
        ts.isTemplateTail(node)
      ) {
        const start = node.getStart(source);
        const end = node.end;
        const fragment =
          ts.isTemplateHead(node) ||
          ts.isTemplateMiddle(node) ||
          ts.isTemplateTail(node)
            ? node.text.trim()
            : node.text;
        // Arguments of t() are the sanctioned path for user-visible strings.
        if (!contains(translationCalls, start, end)) {
          if (contains(attributeInitialisers, start, end)) {
            const attribute = attributeInitialisers.find(
              (range) => start >= range.start && end <= range.end,
            );
            if (attribute && !attribute.structural) text = fragment;
          } else if (contains(expressionContainers, start, end)) {
            text = fragment;
          } else if (
            isHoistedDeclarationLiteral(node) &&
            !HOISTED_PLUMBING_PATTERNS.some((pattern) =>
              pattern.test(node.text),
            )
          ) {
            text = fragment;
          }
        }
      }
      if (text !== undefined && COPY_LIKE.test(text)) {
        violations.push({ file, text });
      }
      node.forEachChild(visit);
    };
    visit(source);
  }
  return violations;
}

function withFixtureFile<T>(
  code: string,
  run: (fixturePath: string) => T,
): T {
  const fixture = join(i18nDir, "__scan_fixture__.tsx");
  try {
    writeFileSync(fixture, code);
    return run(fixture);
  } finally {
    rmSync(fixture, { force: true });
  }
}

function sourceFilesUnder(dir: string): string[] {
  const found: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) {
      found.push(...sourceFilesUnder(path));
    } else if (
      /\.(tsx|jsx)$/.test(entry.name) &&
      !/\.test\.(tsx|jsx)$/.test(entry.name)
    ) {
      found.push(path);
    }
  }
  return found;
}

function catalogKeys(): string[] {
  const catalogDir = join(i18nDir, "en");
  return readdirSync(catalogDir)
    .filter((name) => name.endsWith(".json"))
    .sort()
    .flatMap((name) =>
      Object.keys(
        JSON.parse(readFileSync(join(catalogDir, name), "utf8")) as Record<
          string,
          unknown
        >,
      )
        .sort()
        .map((leaf) => `${name.slice(0, -".json".length)}.${leaf}`),
    );
}

describe("i18n", () => {
  it("t_resolves_key_with_params", () => {
    expect(t("common.thread_row_subject", { subject: "Weekly report" })).toBe(
      "Subject: Weekly report",
    );
    expect(t("errors.quota", { detail: "daily limit reached" })).toContain(
      "daily limit reached",
    );
  });

  it("missing_key_falls_back_to_english_never_blank", () => {
    expect(t("common.no_such_key")).toBe("common.no_such_key");
    expect(t("nowhere.at_all")).toBe("nowhere.at_all");
    expect(t("states.add_gmail_account")).toBe("Add Gmail account");
    for (const key of [...I18N_KEYS, "common.no_such_key"]) {
      expect(t(key).trim().length).toBeGreaterThan(0);
    }
  });

  it("generated_keys_match_catalogs", () => {
    expect([...I18N_KEYS]).toEqual(catalogKeys());
  });

  it("every_on_disk_catalog_key_resolves_via_t", () => {
    for (const key of catalogKeys()) {
      expect(t(key), key).not.toBe(key);
    }
  });

  it("hardcoded_string_scan_catches_text_literals_expressions_and_attributes", () => {
    const code = [
      "export const Fixture = ({ connecting }: { connecting: boolean }) => (",
      "  <div>",
      '    <button type="button" data-testid="add-gmail-account">Add Gmail account</button>',
      '    <button title="Sync now">{connecting ? "Connecting…" : "Add Gmail account"}</button>',
      '    <span>{t("common.unread")}</span>',
      "  </div>",
      ");",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedJsxStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Add Gmail account",
      "Sync now",
      "Connecting…",
      "Add Gmail account",
    ]);
  });

  it("hardcoded_string_scan_catches_template_parts_in_expressions_and_attributes", () => {
    const code = [
      "export const Fixture = ({ name, count }: { name: string; count: number }) => (",
      "  <div>",
      "    <span>{`Hello ${name}, ${count} new`}</span>",
      "    <button title={`Sync ${name}`}>{name}</button>",
      "    <button className={`btn ${name}`} data-testid={`cell-${name}`} />",
      "    <span>{t(`common.${name}`)}</span>",
      "  </div>",
      ");",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedJsxStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Hello",
      "new",
      "Sync",
    ]);
  });

  it("hardcoded_string_scan_catches_copy_hoisted_into_constants", () => {
    const code = [
      "const EMPTY_HINT = \"No messages yet\";",
      "export const Fixture = ({ name }: { name: string }) => {",
      "  const label = \"Add account\";",
      "  const greeting = `Welcome ${name}`;",
      "  const key = \"common.add_gmail_account\";",
      "  const testId = \"add-gmail-account\";",
      "  const glob = \"src/**/*.tsx\";",
      "  return (",
      "    <div data-testid={testId}>",
      "      {greeting} {label} {EMPTY_HINT}",
      "    </div>",
      "  );",
      "};",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedJsxStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "No messages yet",
      "Add account",
      "Welcome",
    ]);
  });

  it("src_tree_has_no_hardcoded_jsx_strings", () => {
    expect(scanForHardcodedJsxStrings(sourceFilesUnder(srcDir))).toEqual([]);
  });
});