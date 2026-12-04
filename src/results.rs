//! The virtualised results grid shared by table browsing and the SQL runner.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _,
    table::{Column, ColumnSort, TableDelegate, TableState},
};
use gpui_kit::*;

use crate::db::ResultSet;

pub type SortHandler = Rc<dyn Fn(String, ColumnSort, &mut App)>;
pub type LoadMoreHandler = Rc<dyn Fn(&mut App)>;

pub struct ResultsDelegate {
    pub set: ResultSet,
    widths: Vec<Pixels>,
    pub sort: Option<(String, ColumnSort)>,
    pub has_more: bool,
    pub loading_more: bool,
    pub on_sort: Option<SortHandler>,
    pub on_load_more: Option<LoadMoreHandler>,
}

const MAX_CELL_CHARS: usize = 300;

impl ResultsDelegate {
    pub fn new() -> Self {
        Self {
            set: ResultSet::default(),
            widths: Vec::new(),
            sort: None,
            has_more: false,
            loading_more: false,
            on_sort: None,
            on_load_more: None,
        }
    }

    pub fn set_result(&mut self, set: ResultSet) {
        self.widths = estimate_widths(&set);
        self.set = set;
    }

    pub fn append_rows(&mut self, rows: Vec<Vec<Option<String>>>) {
        self.set.rows.extend(rows);
    }

    pub fn value(&self, row: usize, col: usize) -> Option<&str> {
        self.set.rows.get(row)?.get(col)?.as_deref()
    }
}

fn estimate_widths(set: &ResultSet) -> Vec<Pixels> {
    set.columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let sample = set
                .rows
                .iter()
                .take(200)
                .map(|r| {
                    r.get(i)
                        .and_then(|v| v.as_deref())
                        .map(|v| v.lines().next().unwrap_or("").chars().count())
                        .unwrap_or(4)
                })
                .max()
                .unwrap_or(0);
            let chars = sample.max(name.chars().count() + 2) as f32;
            px((chars * 7.5 + 24.).clamp(64., 420.))
        })
        .collect()
}

impl TableDelegate for ResultsDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.set.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.set.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let name = self.set.columns[col_ix].clone();
        let mut col = Column::new(name.clone(), name.clone())
            .width(self.widths.get(col_ix).copied().unwrap_or(px(120.)));
        if self.on_sort.is_some() {
            col = match &self.sort {
                Some((c, ColumnSort::Ascending)) if *c == name => col.ascending(),
                Some((c, ColumnSort::Descending)) if *c == name => col.descending(),
                _ => col.sortable(),
            };
        }
        col
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(handler) = self.on_sort.clone() else { return };
        let name = self.set.columns[col_ix].clone();
        self.sort = match sort {
            ColumnSort::Default => None,
            s => Some((name.clone(), s)),
        };
        cx.defer(move |cx| handler(name, sort, cx));
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        match self.value(row_ix, col_ix) {
            None => div()
                .text_color(theme.muted_foreground.opacity(0.7))
                .italic()
                .child("NULL"),
            Some(v) => {
                let mut text: String = v
                    .chars()
                    .take(MAX_CELL_CHARS)
                    .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
                    .collect();
                if v.chars().count() > MAX_CELL_CHARS {
                    text.push('…');
                }
                div().truncate().child(text)
            }
        }
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.value(row_ix, col_ix).unwrap_or("NULL").to_string()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.value(row_ix, col_ix).unwrap_or("NULL").to_string().into())
    }

    fn has_more(&self, _: &App) -> bool {
        self.has_more && !self.loading_more && self.on_load_more.is_some()
    }

    fn load_more_threshold(&self) -> usize {
        100
    }

    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.loading_more || !self.has_more {
            return;
        }
        let Some(handler) = self.on_load_more.clone() else { return };
        self.loading_more = true;
        cx.defer(move |cx| handler(cx));
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("No rows")
    }
}
