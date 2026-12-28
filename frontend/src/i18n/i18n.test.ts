import { readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { describe, expect, it, vi } from "vitest";
import { renderKeys } from "../../scripts/gen-keys.mjs";
import { t } from "./index";
import type { I18nKey } from "./keys";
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
  // aria-current/aria-live values are spec-defined protocol tokens
  // ("page", "true", "polite"…), never rendered copy.
  "aria-current",
  "aria-live",
  "lang",
  "dir",
  "htmlFor",
]);

// Plumbing text that stays legitimate as a plain literal anywhere: i18n keys
// (namespace.leaf shape), multi-segment identifier slugs (test ids, element
// ids, IPC command names), and file paths/globs. Single words are deliberately
// not exempt — they are the shape user-visible copy takes.
const PLUMBING_TEXT_PATTERNS = [
  /^[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*)+$/,
  /^[a-z0-9]+(?:-[a-z0-9]+)+$/,
  /^[a-z0-9]+(?:_[a-z0-9]+)+$/,
  /[*\\/]/,
  // Browser connectivity event names: machine-facing, never shown to users.
  /^(online|offline)$/,
];

const IDENTIFIER_SHAPE = /^[A-Za-z][A-Za-z0-9]*$/;

// Machine-identifier call arguments, not copy: DOM structure queries,
// import.meta build directives, and Error constructors.
const DOM_QUERY_METHODS = new Set([
  "getElementById",
  "getElementsByClassName",
  "getElementsByTagName",
  "querySelector",
  "querySelectorAll",
  "matches",
  "closest",
]);

const ERROR_CONSTRUCTOR = /^(?:[A-Za-z][A-Za-z0-9]*)?Error$/;

const DISCRIMINATOR_OPERATORS = new Set([
  ts.SyntaxKind.EqualsEqualsEqualsToken,
  ts.SyntaxKind.ExclamationEqualsEqualsToken,
  ts.SyntaxKind.EqualsEqualsToken,
  ts.SyntaxKind.ExclamationEqualsToken,
  ts.SyntaxKind.InKeyword,
]);

type StringLike =
  | ts.StringLiteral
  | ts.NoSubstitutionTemplateLiteral
  | ts.TemplateHead
  | ts.TemplateMiddle
  | ts.TemplateTail;

interface Range {
  start: number;
  end: number;
}

function contains(ranges: Range[], start: number, end: number): boolean {
  return ranges.some((range) => start >= range.start && end <= range.end);
}

function isTemplatePart(node: ts.Node): boolean {
  return (
    ts.isTemplateHead(node) ||
    ts.isTemplateMiddle(node) ||
    ts.isTemplateTail(node)
  );
}

function isStringLike(node: ts.Node): node is StringLike {
  return (
    ts.isStringLiteral(node) ||
    ts.isNoSubstitutionTemplateLiteral(node) ||
    isTemplatePart(node)
  );
}

function calleeName(expression: ts.Expression): string | undefined {
  if (ts.isIdentifier(expression)) return expression.text;
  if (ts.isPropertyAccessExpression(expression)) return expression.name.text;
  return undefined;
}

function isImportMetaCall(node: ts.CallExpression): boolean {
  let current: ts.Expression = node.expression;
  while (ts.isPropertyAccessExpression(current)) current = current.expression;
  return current.kind === ts.SyntaxKind.MetaProperty;
}

function isModuleSpecifier(node: ts.Node): boolean {
  const parent = node.parent;
  return (
    (ts.isImportDeclaration(parent) || ts.isExportDeclaration(parent)) &&
    parent.moduleSpecifier === node
  );
}

function inTypePosition(node: ts.Node): boolean {
  for (
    let current = node.parent;
    current !== undefined;
    current = current.parent
  ) {
    if (ts.isTypeNode(current)) return true;
  }
  return false;
}

// Discriminant comparisons (`status === "error"`, `"code" in error`) match
// machine values, not copy.
function isDiscriminatorOperand(node: ts.Node): boolean {
  return (
    ts.isBinaryExpression(node.parent) &&
    DISCRIMINATOR_OPERATORS.has(node.parent.operatorToken.kind)
  );
}

// CSS plumbing: string values inside object literals held by *Style/*Styles
// declarations (grid templates, lengths) are structure, not copy.
function isStyleObjectValue(node: ts.Node): boolean {
  let current = node.parent;
  while (current !== undefined) {
    if (
      ts.isPropertyAssignment(current) ||
      ts.isObjectLiteralExpression(current) ||
      ts.isArrayLiteralExpression(current) ||
      ts.isTemplateExpression(current) ||
      isTemplatePart(current)
    ) {
      current = current.parent;
    } else if (ts.isVariableDeclaration(current)) {
      return (
        ts.isIdentifier(current.name) &&
        /Style$|Styles$/.test(current.name.text)
      );
    } else {
      return false;
    }
  }
  return false;
}

// Identifier-shaped values are exempt only when the enclosing declaration,
// property, or parameter name signals a test id ("testId", "account_id"), so
// hoisted single words like `const EMPTY_INBOX = "Inbox"` stay visible.
function enclosingDeclarationName(node: ts.Node): string | undefined {
  let current = node.parent;
  while (current !== undefined) {
    if (ts.isVariableDeclaration(current)) {
      return ts.isIdentifier(current.name) ? current.name.text : undefined;
    }
    if (ts.isPropertyAssignment(current)) {
      if (ts.isIdentifier(current.name)) return current.name.text;
      if (ts.isStringLiteral(current.name)) return current.name.text;
      return undefined;
    }
    if (ts.isParameter(current)) {
      return ts.isIdentifier(current.name) ? current.name.text : undefined;
    }
    current = current.parent;
  }
  return undefined;
}

function signalsTestId(name: string | undefined): boolean {
  if (name === undefined) return false;
  const words = name.split(/(?<=[a-z0-9])(?=[A-Z])|_/).filter(Boolean);
  const last = words[words.length - 1]?.toLowerCase();
  return last === "id" || last === "ids";
}

function catalogNamespaces(): Set<string> {
  return new Set(
    readdirSync(join(i18nDir, "en"))
      .filter((name) => name.endsWith(".json"))
      .map((name) => name.slice(0, -".json".length)),
  );
}

function isPlumbingText(node: StringLike): boolean {
  if (
    PLUMBING_TEXT_PATTERNS.some((pattern) => pattern.test(node.text)) ||
    catalogNamespaces().has(node.text)
  ) {
    return true;
  }
  return (
    IDENTIFIER_SHAPE.test(node.text) &&
    signalsTestId(enclosingDeclarationName(node))
  );
}

function scanForHardcodedStrings(files: string[]): Violation[] {
  const violations: Violation[] = [];
  for (const file of files) {
    const source = ts.createSourceFile(
      file,
      readFileSync(file, "utf8"),
      ts.ScriptTarget.Latest,
      true,
      /\.jsx$|\.tsx$/.test(file) ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
    );

    const translationCalls: Range[] = [];
    const plumbingCalls: Range[] = [];
    const attributeInitialisers: Array<Range & { structural: boolean }> = [];

    const collectContexts = (node: ts.Node) => {
      if (ts.isCallExpression(node)) {
        const range = { start: node.getStart(source), end: node.end };
        if (ts.isIdentifier(node.expression) && node.expression.text === "t") {
          // Only the key argument is exempt; string params are copy that
          // belongs in the catalog, so they must be flagged.
          const keyArgument = node.arguments[0];
          if (keyArgument !== undefined) {
            translationCalls.push({
              start: keyArgument.getStart(source),
              end: keyArgument.end,
            });
          }
        } else if (
          isImportMetaCall(node) ||
          DOM_QUERY_METHODS.has(calleeName(node.expression) ?? "")
        ) {
          plumbingCalls.push(range);
        }
      } else if (ts.isNewExpression(node)) {
        const name = ts.isIdentifier(node.expression)
          ? node.expression.text
          : undefined;
        if (name !== undefined && ERROR_CONSTRUCTOR.test(name)) {
          plumbingCalls.push({ start: node.getStart(source), end: node.end });
        }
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
      } else if (isStringLike(node)) {
        const start = node.getStart(source);
        const end = node.end;
        const attribute = attributeInitialisers.find(
          (range) => start >= range.start && end <= range.end,
        );
        const structural =
          (attribute !== undefined && attribute.structural) ||
          contains(translationCalls, start, end) ||
          contains(plumbingCalls, start, end) ||
          isModuleSpecifier(node) ||
          inTypePosition(node) ||
          isDiscriminatorOperand(node) ||
          isStyleObjectValue(node);
        if (!structural && !isPlumbingText(node)) {
          text = isTemplatePart(node) ? node.text.trim() : node.text;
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
  extension = ".tsx",
): T {
  const fixture = join(i18nDir, `__scan_fixture__${extension}`);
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
      /\.(tsx|jsx|ts)$/.test(entry.name) &&
      !/\.test\.(tsx|jsx|ts)$/.test(entry.name)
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

function tUnchecked(key: string): string {
  return t(key as I18nKey);
}

describe("i18n", () => {
  it("t_resolves_key_with_params", () => {
    expect(t("common.thread_row_subject", { subject: 42 })).toBe(
      "Subject: 42",
    );
    expect(t("errors.quota", { detail: 7 })).toContain("7");
  });

  it("missing_key_falls_back_to_english_never_blank", () => {
    expect(tUnchecked("common.no_such_key")).toBe("common.no_such_key");
    expect(tUnchecked("nowhere.at_all")).toBe("nowhere.at_all");
    expect(tUnchecked("states.add_gmail_account")).toBe("Add Gmail account");
    for (const key of [...I18N_KEYS, "common.no_such_key"]) {
      expect(tUnchecked(key).trim().length).toBeGreaterThan(0);
    }
  });

  it("missing_key_warns_once_per_key_in_dev_mode", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      tUnchecked("common.dev_warn_probe");
      tUnchecked("common.dev_warn_probe");
      expect(warn).toHaveBeenCalledTimes(1);
      expect(warn).toHaveBeenCalledWith("common.dev_warn_probe");
    } finally {
      warn.mockRestore();
    }
  });

  it("generated_keys_match_catalogs", () => {
    expect([...I18N_KEYS]).toEqual(catalogKeys());
  });

  it("render_keys_emits_valid_fallback_for_empty_catalog", () => {
    const output = renderKeys([]);
    expect(output).toContain("export type I18nKey = never;");
    expect(output).not.toContain("I18nKey =\n;");
  });

  it("every_on_disk_catalog_key_resolves_via_t", () => {
    for (const key of catalogKeys()) {
      expect(tUnchecked(key), key).not.toBe(key);
    }
  });

  it("hardcoded_string_scan_fails_on_jsx_literal", () => {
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
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Add Gmail account",
      "Sync now",
      "Connecting…",
      "Add Gmail account",
    ]);
  });

  it("hardcoded_string_scan_flags_string_values_in_t_params", () => {
    const code = [
      'export const failure = () => t("errors.network", { detail: "daily limit reached" });',
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "daily limit reached",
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
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Hello",
      "new",
      "Sync",
    ]);
  });

  it("hardcoded_string_scan_catches_copy_hoisted_into_constants", () => {
    const code = [
      'const EMPTY_HINT = "No messages yet";',
      "export const Fixture = ({ name }: { name: string }) => {",
      '  const label = "Add account";',
      "  const greeting = `Welcome ${name}`;",
      '  const key = "common.add_gmail_account";',
      '  const testId = "add-gmail-account";',
      '  const glob = "src/**/*.tsx";',
      "  return (",
      '    <div data-testid={testId}>',
      "      {greeting} {label} {EMPTY_HINT}",
      "    </div>",
      "  );",
      "};",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "No messages yet",
      "Add account",
      "Welcome",
    ]);
  });

  it("hardcoded_string_scan_catches_single_word_copy_and_hoisted_ternary", () => {
    const code = [
      'const EMPTY_INBOX = "Inbox";',
      'const testId = "Inbox";',
      "export const Fixture = ({ ready }: { ready: boolean }) => {",
      '  const status = ready ? "Syncing" : "Paused";',
      '  return <div data-testid={testId}>{EMPTY_INBOX} {status}</div>;',
      "};",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Inbox",
      "Syncing",
      "Paused",
    ]);
  });

  it("hardcoded_string_scan_catches_copy_in_ts_files_and_call_arguments", () => {
    const code = [
      'const HINT = "Syncing messages";',
      "export function banner(name: string): string {",
      "  return wrap(`Hello ${name}`);",
      "}",
      "function wrap(text: string): string {",
      "  return text;",
      "}",
    ].join("\n");
    const violations = withFixtureFile(
      code,
      (fixture) => scanForHardcodedStrings([fixture]),
      ".ts",
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Syncing messages",
      "Hello",
    ]);
  });

  it("hardcoded_string_scan_catches_indirect_initializer_copy", () => {
    const code = [
      'const config = { title: "Account settings", tags: ["inbox"] };',
      "export function hint(): string {",
      '  return "All caught up";',
      "}",
      'export function greet(name = "stranger"): string {',
      "  return `Hello ${name}`;",
      "}",
    ].join("\n");
    const violations = withFixtureFile(code, (fixture) =>
      scanForHardcodedStrings([fixture]),
    );
    expect(violations.map((violation) => violation.text)).toEqual([
      "Account settings",
      "inbox",
      "All caught up",
      "stranger",
      "Hello",
    ]);
  });

  it("src_tree_has_no_hardcoded_strings", () => {
    expect(scanForHardcodedStrings(sourceFilesUnder(srcDir))).toEqual([]);
  });
});
