//! Long text that a screen cuts, so that it opens at once: a line says how much shows, and a
//! click shows more.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{App, Div, Global, SharedString, Stateful, div, px};

/// The lines that one click adds.
const STEP: usize = 2000;

/// The lines that clicks added, by text.
#[derive(Default)]
struct Shown(HashMap<String, usize>);

impl Global for Shown {}

/// The number of lines to draw of the text `key`, when a screen starts with `first` lines.
pub fn cap(key: &str, first: usize, cx: &App) -> usize {
    first
        + cx.try_global::<Shown>()
            .and_then(|s| s.0.get(key).copied())
            .unwrap_or(0)
}

/// The line under a cut text. `None` when the text is whole.
pub fn more(key: &str, first: usize, total: usize, cx: &App) -> Option<Stateful<Div>> {
    let shown = cap(key, first, cx);
    let text = words(shown, total)?;
    let name = key.to_string();
    Some(
        div()
            .id(SharedString::from(format!("more-{key}")))
            .flex_none()
            .py(px(10.))
            .cursor_pointer()
            .underline()
            .hover(|s| s.opacity(0.75))
            .on_click(move |_, _, cx| {
                *cx.default_global::<Shown>()
                    .0
                    .entry(name.clone())
                    .or_default() += STEP;
                cx.refresh_windows();
            })
            .child(text),
    )
}

fn words(shown: usize, total: usize) -> Option<String> {
    let rest = total.checked_sub(shown).filter(|n| *n > 0)?;
    Some(if rest <= STEP {
        format!("{shown} of {total} lines. Show the rest.")
    } else {
        format!("{shown} of {total} lines. Show {STEP} more.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_text_has_no_line() {
        assert_eq!(words(120, 0), None);
        assert_eq!(words(120, 120), None);
    }

    #[test]
    fn a_cut_text_says_what_a_click_does() {
        assert_eq!(words(120, 121).unwrap(), "120 of 121 lines. Show the rest.");
        assert_eq!(
            words(120, 9000).unwrap(),
            "120 of 9000 lines. Show 2000 more."
        );
    }
}
