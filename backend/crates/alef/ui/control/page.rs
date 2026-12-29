// SPDX-License-Identifier: MIT OR Apache-2.0
//! The scripts `alef control` runs in the page to find things on it.
use super::args::Target;

/// Prints the visible controls and headings: centre, size, kind, name, value.
pub(super) const TREE: &str = r#"(() => {
  const kinds = 'a,button,input,select,textarea,h1,h2,h3,[role],[tabindex],[contenteditable]';
  const lines = [];
  for (const e of document.querySelectorAll(kinds)) {
    const r = e.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) continue;
    const name = e.getAttribute('aria-label') || (e.textContent || '').trim() || e.placeholder || e.title;
    const state = ['aria-pressed', 'aria-selected', 'aria-checked', 'aria-expanded', 'disabled']
      .filter(a => e.hasAttribute(a) && e.getAttribute(a) !== 'false').map(a => ' ' + a.replace('aria-', ''));
    const value = typeof e.value === 'string' && e.value !== '' ? ' = ' + JSON.stringify(e.value) : '';
    const focus = e === document.activeElement ? ' focused' : '';
    lines.push(`${Math.round(r.x + r.width / 2)},${Math.round(r.y + r.height / 2)} ${Math.round(r.width)}x${Math.round(r.height)} `
      + `${e.getAttribute('role') || e.localName} ${JSON.stringify(name.replace(/\s+/g, ' ').slice(0, 80))}${value}${state.join('')}${focus}`);
  }
  return lines.join('\n');
})()"#;

pub(super) const TEXT: &str = "document.body ? document.body.innerText : ''";

/// A script that answers `[x, y]`, the middle of the target brought into view, or `null`.
pub(super) fn locate(target: &Target) -> String {
    let find = match target {
        Target::Point(x, y) => return format!("[{x}, {y}]"),
        Target::Selector(selector) => format!(
            "[...document.querySelectorAll({})].find(shown)",
            literal(selector)
        ),
        // The innermost element of that text: its parents have the same text.
        Target::Text(text) => format!(
            "(() => {{ const t = {}; const is = e => shown(e) && ((e.textContent || '').trim() === t \
             || e.getAttribute('aria-label') === t || e.title === t); \
             let e = [...document.querySelectorAll('body *')].find(is); \
             for (let c = e; c; c = [...c.children].find(is)) e = c; return e; }})()",
            literal(text)
        ),
    };
    format!(
        "(() => {{ const shown = e => {{ const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0; }}; \
         const e = {find}; if (!e) return null; \
         let r = e.getBoundingClientRect(); \
         if (r.top < 0 || r.left < 0 || r.bottom > innerHeight || r.right > innerWidth) {{ \
         e.scrollIntoView({{ block: 'nearest', inline: 'nearest' }}); r = e.getBoundingClientRect(); }} \
         return [r.x + r.width / 2, r.y + r.height / 2]; }})()"
    )
}

/// A JSON string is a script string.
fn literal(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_cannot_break_out_of_the_script() {
        let script = locate(&Target::Selector("a\"]); alert(1); //\n".into()));
        assert!(script.contains(r#"querySelectorAll("a\"]); alert(1); //\n")"#));
        assert_eq!(locate(&Target::Point(1.0, 2.5)), "[1, 2.5]");
    }
}
