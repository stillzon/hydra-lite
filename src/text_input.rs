use gpui::{
    div, prelude::*, px, rgb, rgba, App, Context, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, Render, SharedString, Window,
};

pub enum TextFieldEvent {
    Changed,
    Submit(String),
}

pub struct TextField {
    pub value: String,
    pub placeholder: SharedString,
    focus_handle: FocusHandle,
    selected_all: bool,
}

impl EventEmitter<TextFieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextField {
    pub fn new(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        initial: impl Into<String>,
    ) -> Self {
        Self {
            value: initial.into(),
            placeholder: placeholder.into(),
            focus_handle: cx.focus_handle(),
            selected_all: false,
        }
    }

    pub fn set_value(&mut self, v: String, cx: &mut Context<Self>) {
        self.value = v;
        self.selected_all = false;
        cx.notify();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let ctrl = ev.keystroke.modifiers.control;
        if ctrl && key == "v" {
            if let Some(clip) = cx.read_from_clipboard().and_then(|c| c.text()) {
                let clean: String = clip.chars().filter(|c| *c != '\n' && *c != '\r').collect();
                if self.selected_all {
                    self.value.clear();
                    self.selected_all = false;
                }
                self.value.push_str(&clean);
                cx.emit(TextFieldEvent::Changed);
                cx.notify();
            }
            return;
        }
        if ctrl && key == "c" {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(self.value.clone()));
            return;
        }
        if ctrl && key == "a" {
            if !self.value.is_empty() {
                self.selected_all = true;
                cx.notify();
            }
            return;
        }
        if ctrl && key == "backspace" {
            self.selected_all = false;
            while self.value.ends_with(' ') {
                self.value.pop();
            }
            while let Some(c) = self.value.chars().last() {
                if c == ' ' {
                    break;
                }
                self.value.pop();
            }
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
            return;
        }
        match key {
            "backspace" => {
                if self.selected_all {
                    self.value.clear();
                    self.selected_all = false;
                    cx.emit(TextFieldEvent::Changed);
                    cx.notify();
                } else if self.value.pop().is_some() {
                    cx.emit(TextFieldEvent::Changed);
                    cx.notify();
                }
            }
            "enter" => {
                self.selected_all = false;
                cx.emit(TextFieldEvent::Submit(self.value.clone()));
            }
            "escape" => {
                self.selected_all = false;
                if !self.value.is_empty() {
                    self.value.clear();
                    cx.emit(TextFieldEvent::Changed);
                    cx.notify();
                }
            }
            "space" if !ctrl && !ev.keystroke.modifiers.alt => {
                if self.selected_all {
                    self.value.clear();
                    self.selected_all = false;
                }
                self.value.push(' ');
                cx.emit(TextFieldEvent::Changed);
                cx.notify();
            }
            _ => {
                if !ctrl && !ev.keystroke.modifiers.alt {
                    if let Some(ch) = ev.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && !ch.chars().all(|c| c.is_control()) {
                            if self.selected_all {
                                self.value.clear();
                                self.selected_all = false;
                            }
                            self.value.push_str(ch);
                            cx.emit(TextFieldEvent::Changed);
                            cx.notify();
                        }
                    }
                }
            }
        }
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let empty = self.value.is_empty();
        let long_tail = focused && self.value.chars().count() > 42;
        let display = if empty {
            self.placeholder.clone()
        } else if focused {
            SharedString::from(format!("{}|", self.value))
        } else {
            SharedString::from(self.value.clone())
        };

        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.selected_all = false;
                    window.focus(&this.focus_handle);
                    cx.notify();
                }),
            )
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .h(px(36.))
            .px_3()
            .bg(if self.selected_all && focused {
                rgb(0x1f2230)
            } else {
                rgb(0x0d0d11)
            })
            .rounded(px(7.))
            .border_1()
            .border_color(if focused {
                rgba(0xdadbe1cc)
            } else {
                rgba(0xffffff1a)
            })
            .overflow_hidden()
            .cursor_text()
            .child(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .when(long_tail, |el| el.justify_end())
                    .text_sm()
                    .text_color(if empty { rgb(0x767a85) } else { rgb(0xf0f1f7) })
                    .child(display),
            )
    }
}
