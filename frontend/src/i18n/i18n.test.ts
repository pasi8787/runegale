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

function scanForHardcodedJsxText(files: string[]): Violation[] {
  const violations: Violation[] = [];
  for (const file of files) {
    const source = ts.createSourceFile(
      file,
      readFileSync(file, "utf8"),
      ts.ScriptTarget.Latest,
      true,
      ts.ScriptKind.TSX,
    );
    const visit = (node: ts.Node) => {
      if (ts.isJsxText(node)) {
        const text = node.getText(source).trim();
        if (/\p{L}{2,}/u.test(text)) violations.push({ file, text });
      }
      node.forEachChild(visit);
    };
    visit(source);
  }
  return violations;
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

  it("hardcoded_string_scan_fails_on_jsx_literal", () => {
    const fixture = join(i18nDir, "__scan_fixture__.tsx");
    try {
      writeFileSync(
        fixture,
        'export const Fixture = () => <button>Add Gmail account</button>;\n',
      );
      const violations = scanForHardcodedJsxText([fixture]);
      expect(violations).toHaveLength(1);
      expect(violations[0]?.text).toBe("Add Gmail account");
    } finally {
      rmSync(fixture, { force: true });
    }
  });

  it("src_tree_has_no_hardcoded_jsx_text", () => {
    expect(scanForHardcodedJsxText(sourceFilesUnder(srcDir))).toEqual([]);
  });
});