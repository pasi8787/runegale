use std::fs;
use std::path::PathBuf;

use runegale_mailcore::sanitize::{sanitize, REMOTE_IMAGE_PLACEHOLDER};

#[test]
fn cid_pipeline_invariants_cid_and_data_srcs_stripped_sentinel_survives() {
    // #69 resolves inline images locally: the IPC layer replaces `cid:`
    // references with sentinel tokens before sanitization and swaps the
    // tokens for data: URLs inside the rendered frame. These sanitizer
    // behaviors are the contract that makes that safe: raw `cid:` and
    // `data:` src attributes must never survive, sentinel tokens must
    // pass through untouched.
    let out = sanitize(r#"<img src="cid:logo@example.com" alt="logo">"#);
    assert!(!out.to_lowercase().contains("cid:"), "{out}");
    assert!(out.contains("alt=\"logo\""), "{out}");

    let out = sanitize(r#"<img src="data:image/png;base64,iVBORw0KGgo=">"#);
    assert!(!out.to_lowercase().contains("data:"), "{out}");

    let out = sanitize(r#"<img src="__runegale_cid_0__" alt="logo"><p>__runegale_cid_1__</p>"#);
    assert!(out.contains(r#"src="__runegale_cid_0__""#), "{out}");
    assert!(out.contains("__runegale_cid_1__"), "{out}");
}

#[test]
fn script_iframe_object_embed_form_stripped() {
    let html = r#"<p>before</p>
<script>alert(1)</script>
<iframe src="http://evil.example.com/f" width="100">frame text</iframe>
<object data="http://evil.example.com/x.swf">object text</object>
<embed src="http://evil.example.com/x.swf">
<form action="http://evil.example.com/steal"><button type="submit">go</button></form>
<p>after</p>"#;
    let out = sanitize(html);
    let lower = out.to_lowercase();
    for tag in [
        "<script", "<iframe", "<object", "<embed", "<form", "<button",
    ] {
        assert!(!lower.contains(tag), "{tag} survived: {out}");
    }
    assert!(out.contains("before"), "{out}");
    assert!(out.contains("after"), "{out}");
    assert!(
        out.contains("go"),
        "form text should survive unwrapping: {out}"
    );
}

#[test]
fn event_handler_attributes_removed() {
    let html = r#"<img src="/ok.png" onerror="alert(1)" onclick="alert(2)" ONLOAD="alert(3)" alt="x">
<div onmouseover="alert(4)">text</div>
<a href="https://example.com/" onclick="alert(5)">link</a>
<marquee onstart="alert(6)">scroll</marquee>"#;
    let out = sanitize(html);
    let lower = out.to_lowercase();
    for handler in ["onerror", "onclick", "onload", "onmouseover", "onstart"] {
        assert!(!lower.contains(handler), "{handler} survived: {out}");
    }
    assert!(out.contains(r#"src="/ok.png""#), "{out}");
    assert!(out.contains("text"), "{out}");
    assert!(out.contains("scroll"), "{out}");
    assert!(
        out.contains(r#"href="https://example.com/""#),
        "links survive: {out}"
    );
}

#[test]
fn javascript_urls_neutralized() {
    let html = r#"<a href="javascript:alert(1)">a</a>
<a href="JaVaScRiPt:alert(2)">b</a>
<a href="javas&#99;ript:alert(3)">c</a>
<a href="vbscript:msgbox(4)">d</a>
<a href="data:text/html;base64,PHNjcmlwdD5hbGVydCg1KTwvc2NyaXB0Pg==">e</a>
<img src="javascript:alert(6)">
<div style="background:url(javascript:alert(7));color:red">g</div>"#;
    let out = sanitize(html);
    let lower = out.to_lowercase();
    for scheme in ["javascript:", "vbscript:", "data:text/html"] {
        assert!(!lower.contains(scheme), "{scheme} survived: {out}");
    }
    assert!(!out.contains("alert"), "payload text survived: {out}");
    assert!(out.contains("color:red"), "safe style survived: {out}");
}

#[test]
fn remote_img_src_rewritten_to_local_placeholder() {
    let html = r#"<img src="http://example.com/a.png" alt="a" width="10">
<img src="https://example.com/b.png">
<img src="HTTP://EXAMPLE.COM/C.PNG">
<img src="//example.com/d.png">
<img src=" //example.com/e.png">
<img src="htt&#10;p://example.com/f.png">
<img src="&#9;//example.com/g.png">
<img src="http:/evil.example.com/h.png">
<img src="http:\evil.example.com\i.png">
<img src="http:evil.example.com/j.png">
<img src="https:evil.example.com/k.png">
<img src="\/evil.example.com/l.png">
<img src="/\evil.example.com/m.png">
<img src="\\evil.example.com/n.png">
<img src="/local.png">
<img src="cid:inline@example.com">
<a href="http://example.com/link">link stays clickable</a>"#;
    let out = sanitize(html);
    assert_eq!(
        out.matches(REMOTE_IMAGE_PLACEHOLDER).count(),
        14,
        "every remote img src (incl. case/tab/newline/space/backslash variants) rewrites: {out}"
    );
    assert!(out.contains(r#"src="/local.png""#), "{out}");
    assert!(!out.contains("cid:"), "cid: src should be dropped: {out}");
    assert!(
        out.contains(r#"href="http://example.com/link""#),
        "links are not rewritten: {out}"
    );
    assert!(out.contains(r#"alt="a""#), "{out}");
    assert!(out.contains(r#"width="10""#), "{out}");
    let lower = out.to_lowercase();
    assert!(!lower.contains("src=\"http"), "{out}");
    assert!(!lower.contains("src=\"//"), "{out}");
}

#[test]
fn dangerous_style_declarations_dropped() {
    let html = r#"<div style="width:expression(alert(42))">x</div>
<div style="-moz-binding:url(http://evil.example.com/x.xml);behavior:url(x.htc);color:red">y</div>
<div style="font-size:12px;text-align:center">z</div>"#;
    let out = sanitize(html);
    assert!(!out.contains("-moz-binding"), "{out}");
    assert!(!out.contains("behavior:"), "{out}");
    assert!(
        !out.contains("alert(42)"),
        "expression() payload survived (ammonia mangles unknown CSS functions): {out}"
    );
    assert!(out.contains("color:red"), "{out}");
    assert!(out.contains("font-size:12px"), "{out}");
    assert!(out.contains("text-align:center"), "{out}");
}

#[test]
fn text_quotes_escaped_for_srcdoc_embedding() {
    let out = sanitize(r#"<p>say "hi" to "world" and it's fine</p>"#);
    assert!(
        out.contains("say &quot;hi&quot; to &quot;world&quot;"),
        "text quotes must be escaped: {out}"
    );
    assert!(
        out.contains("it&#39;s"),
        "text apostrophes must be escaped too: {out}"
    );
    assert!(
        !out.contains('\''),
        "no raw apostrophe may survive for single-quoted srcdoc: {out}"
    );
    // Attribute delimiters remain raw (standard HTML serialization); #69
    // escapes the whole string for attribute context. The invariant this
    // guarantees: raw quotes never appear in text, so embedding only has to
    // handle delimiters.
}

#[test]
fn safe_html_layout_survives() {
    let html = r##"<table width="600" border="0" cellpadding="5" cellspacing="0" style="border-collapse:collapse">
<tbody><tr><td bgcolor="#ffffff" valign="top" width="50%" style="padding:8px;font-family:Arial,sans-serif">cell</td></tr></tbody></table>
<p style="color:#333333;font-size:14px;text-align:center;line-height:1.5">Hello</p>
<h1 style="font-weight:bold">Title</h1>
<a href="https://example.com/" style="color:blue;text-decoration:underline">link</a>
<img src="/assets/logo.png" alt="logo" width="120" height="40">
<ul><li style="margin-left:20px">item</li></ul>"##;
    let out = sanitize(html);
    assert!(out.contains("<table"), "{out}");
    assert!(out.contains(r#"width="600""#), "{out}");
    assert!(out.contains(r#"cellpadding="5""#), "{out}");
    assert!(out.contains("border-collapse:collapse"), "{out}");
    assert!(out.contains(r##"bgcolor="#ffffff""##), "{out}");
    assert!(out.contains(r#"valign="top""#), "{out}");
    assert!(out.contains("padding:8px"), "{out}");
    assert!(out.contains("font-family"), "{out}");
    assert!(out.contains("Arial"), "{out}");
    assert!(out.contains("color:#333333"), "{out}");
    assert!(out.contains("text-align:center"), "{out}");
    assert!(out.contains("line-height:1.5"), "{out}");
    assert!(out.contains("<h1"), "{out}");
    assert!(out.contains(r#"href="https://example.com/""#), "{out}");
    assert!(out.contains("noopener"), "links get rel hardening: {out}");
    assert!(out.contains(r#"src="/assets/logo.png""#), "{out}");
    assert!(out.contains(r#"alt="logo""#), "{out}");
    assert!(out.contains("<li"), "{out}");
    assert!(out.contains("margin-left:20px"), "{out}");
}

/// Strings that must never appear in sanitized hostile output. Text nodes are
/// escaped by the serializer, so a match means a live tag/attribute survived.
const FORBIDDEN_SUBSTRINGS: &[&str] = &[
    "<script",
    "<iframe",
    "<object",
    "<embed",
    "<form",
    "<style",
    "<svg",
    "<math",
    "<template",
    "<noscript",
    "<base",
    "<meta",
    "<link",
    "<input",
    "<button",
    "<applet",
    "<frame",
    "<frameset",
    "<marquee",
    "<body",
    "<video",
    "<audio",
    "<source",
    "<param",
    "<!--",
    "javascript:",
    "vbscript:",
    "livescript:",
    "mocha:",
    "data:text/html",
    "data:text/javascript",
    "data:application",
    "data:image/svg",
    "onerror=",
    "onload=",
    "onclick=",
    "onmouseover=",
    "onfocus=",
    "onstart=",
    "onbegin=",
    "ontoggle=",
    "oninput=",
    "onchange=",
    "onsubmit=",
    "-moz-binding",
    "behavior:",
    "expression(alert",
];

#[test]
fn hostile_fixture_suite_produces_no_network_reference() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hostile");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("fixture dir {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    assert!(
        paths.len() >= 5,
        "expected at least the five issue-mandated fixtures, found {}",
        paths.len()
    );

    for path in &paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let html = fs::read_to_string(path).unwrap_or_else(|e| panic!("read fixture {name}: {e}"));
        let out = sanitize(&html);
        println!("=== fixture {name} ===\n{out}\n");

        let lower = out.to_lowercase();
        for needle in FORBIDDEN_SUBSTRINGS {
            assert!(
                !lower.contains(needle),
                "fixture {name} leaked {needle:?}: {out}"
            );
        }
        // No remote reference can fire from an img src on load: every
        // surviving src must be the local placeholder or a single-slash
        // relative path (which also rules out host-only forms like
        // `http:evil.example.com`, `\\evil.example.com`, `\/evil…`).
        // Remote url() inside inline styles is intentionally kept (issue
        // #67 acceptance criteria); the #69 CSP makes such fetches inert.
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("src=\"") {
            let after = &rest[pos + 5..];
            let value = after.split('\"').next().unwrap_or_default();
            // Browsers treat `\` like `/` in paths, so normalize before the
            // check: `\evil…` and `/\evil…` are host-only and must not pass
            // as relative paths.
            let normalized = value.replace('\\', "/");
            assert!(
                normalized == REMOTE_IMAGE_PLACEHOLDER
                    || (normalized.starts_with('/') && !normalized.starts_with("//")),
                "fixture {name} img src escapes local placeholder ({value:?}): {out}"
            );
            rest = &after[value.len()..];
        }
    }
}
