//! Math draws as its source with the dollar signs hidden away from the
//! caret, prices stay prose, and display math passes unmodified source
//! (including multiline `\\` and bare `\begin{align}...\end{align}` blocks)
//! to the math renderer.

use std::sync::{Arc, Mutex};

use editor_egui::{MathMetrics, MathRenderer};

use crate::support;
use support::{caret_at, drew_text, editor, find, find_after, harness, harness_with, hid_text};

#[derive(Clone, Default)]
struct RecordingMath(Arc<Mutex<Vec<(String, bool)>>>);

impl RecordingMath {
    fn calls(&self) -> Vec<(String, bool)> {
        self.0.lock().unwrap().clone()
    }
}

impl MathRenderer for RecordingMath {
    fn measure(&self, latex: &str, display: bool, _font_size: f32) -> Option<MathMetrics> {
        self.0.lock().unwrap().push((latex.to_owned(), display));
        Some(MathMetrics {
            width: 80.0,
            ascent: 20.0,
            descent: 10.0,
        })
    }

    fn show(
        &self,
        _ui: &mut egui::Ui,
        _latex: &str,
        _display: bool,
        _font_size: f32,
        _color: egui::Color32,
        _rect: egui::Rect,
    ) {
    }
}

#[test]
fn math_draws_its_source_and_hides_its_dollar_signs() {
    let note =
        "intro\n\nUse $x^2 + y^2$ and $$E = mc^2$$.\n\n$$\na*b*c\n$$\n\nIt costs $5 or $10.\n";
    let harness = harness(note);
    let editor = editor(&harness);

    for source in ["x^2 + y^2", "E = mc^2", "a*b*c", "It costs $5 or $10."] {
        assert!(drew_text(editor, find(editor, source)), "{source:?}");
    }
    let inline = find(editor, "$x^2");
    assert!(hid_text(editor, (inline.0, inline.0 + 1)));
    let display = find(editor, "$$E");
    assert!(hid_text(editor, (display.0, display.0 + 2)));
    let block = find_after(editor, "$$\n", 30);
    assert!(hid_text(editor, (block.0, block.0 + 2)));
}

#[test]
fn multiline_display_math_passes_unmodified_source_and_reveals_on_caret() {
    let note = "intro\n\n$$\na = b \\\\\n= c + d \\\\\n+ e \\\\\n- f\n$$\n";
    let recorder = RecordingMath::default();
    let r = recorder.clone();
    let mut harness = harness_with(note, move |editor| {
        editor.set_math_renderer(Box::new(r.clone()));
    });

    let calls = recorder.calls();
    assert!(
        calls.iter().any(|(latex, display)| *display
            && !latex.contains('\x01')
            && latex.trim() == "a = b \\\\\n= c + d \\\\\n+ e \\\\\n- f"),
        "expected unmodified multiline latex, got {calls:?}"
    );
    let block = find(editor(&harness), "a = b");
    assert!(hid_text(editor(&harness), block));

    caret_at(&mut harness, block.0);
    assert!(drew_text(editor(&harness), block));
}

#[test]
fn multiline_display_math_adjacent_to_prose_renders_both() {
    let note = "intro\n\nBefore:\n$$\nx &= 1 \\\\\n&= y\n$$\nAfter.\n";
    let recorder = RecordingMath::default();
    let r = recorder.clone();
    let harness = harness_with(note, move |editor| {
        editor.set_math_renderer(Box::new(r.clone()));
    });
    let ed = editor(&harness);

    assert!(drew_text(ed, find(ed, "Before:")));
    assert!(drew_text(ed, find(ed, "After.")));
    assert!(hid_text(ed, find(ed, "x &= 1")));
    let calls = recorder.calls();
    assert!(
        calls
            .iter()
            .any(|(latex, display)| *display && latex.trim() == "x &= 1 \\\\\n&= y"),
        "expected adjacent display math latex, got {calls:?}"
    );
}

#[test]
fn bare_align_environment_renders_and_reveals_on_caret() {
    let note = "intro\n\n\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}\n";
    let recorder = RecordingMath::default();
    let r = recorder.clone();
    let mut harness = harness_with(note, move |editor| {
        editor.set_math_renderer(Box::new(r.clone()));
    });

    let calls = recorder.calls();
    assert!(
        calls.iter().any(|(latex, display)| *display
            && latex.trim() == "\\begin{align}\na &= b \\\\\nc &= d\n\\end{align}"),
        "expected bare align latex, got {calls:?}"
    );
    let env = find(editor(&harness), "a &= b");
    assert!(hid_text(editor(&harness), env));

    caret_at(&mut harness, env.0);
    assert!(drew_text(editor(&harness), env));
}
