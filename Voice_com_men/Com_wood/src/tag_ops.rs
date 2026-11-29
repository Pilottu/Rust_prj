use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::command_pool::tree_category;
use crate::repository::{self, PairDef, TagBinding, TagSource};
use crate::state::{AppState, CADTree, RawItem};
use crate::{AppWindow, TagRow};

/// Приращение по умолчанию (шаг), в процентах.
const DEFAULT_STEP: f64 = 5.0;

fn stem_of(text: &str) -> String {
    vcm_norm::command_form(text).key.to_string()
}

fn find_node(state: &AppState, node_id: i32) -> Option<(&CADTree, &RawItem)> {
    state.trees.iter().find_map(|tree| {
        tree.items
            .iter()
            .find(|item| item.id == node_id)
            .map(|item| (tree, item))
    })
}

/// Локация от внутренней к внешней: «ванна Второй этаж».
fn place_text(tree: &CADTree, item: &RawItem) -> String {
    let mut parts = vec![item.text.trim().to_string()];
    let mut seen = vec![item.id];
    let mut current = item.parent_id;
    while let Some(parent) = tree.items.iter().find(|i| i.id == current) {
        if seen.contains(&parent.id) {
            break;
        }
        seen.push(parent.id);
        parts.push(parent.text.trim().to_string());
        current = parent.parent_id;
    }
    parts.join(" ")
}

struct Parts {
    verb: String,
    /// Всё, кроме глагола и числа: объект и локация (изнутри наружу).
    tail: String,
    /// CmdKey без первого узла: у «Включить X» и «Выключить X» он одинаковый.
    tail_key: String,
    /// Узлы цепочки без глагола и без числового узла: по нему приращение
    /// «Увеличить Громкость …» находит установку «Сделай Громкость … 0-100».
    ids_key: String,
}

fn split_parts(state: &AppState, cmd_key: &str, fallback: &str) -> Parts {
    let tail_key = cmd_key
        .split_once('-')
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_default();
    let (mut command, mut object, mut place) = (vec![], vec![], vec![]);
    let mut ids: Vec<String> = Vec::new();
    let mut complete = true;
    for (position, id) in cmd_key
        .split('-')
        .filter_map(|part| part.parse::<i32>().ok())
        .enumerate()
    {
        let Some((tree, item)) = find_node(state, id) else {
            complete = false;
            break;
        };
        let text = item.text.trim().to_string();
        if vcm_norm::command_form(&text).slot.is_some() {
            continue;
        }
        if position > 0 {
            ids.push(id.to_string());
        }
        let category = tree_category(tree).unwrap_or_default().to_lowercase();
        if position == 0 || category.starts_with("ком") {
            command.push(text);
        } else if category.starts_with("лок") {
            place.push(place_text(tree, item));
        } else {
            object.push(text);
        }
    }
    let ids_key = ids.join("-");
    if complete && !command.is_empty() {
        return Parts {
            verb: command.join(" "),
            tail: object.into_iter().chain(place).collect::<Vec<_>>().join(" "),
            tail_key,
            ids_key,
        };
    }
    let mut words = fallback.split_whitespace();
    let verb = words.next().unwrap_or("").to_string();
    Parts { verb, tail: words.collect::<Vec<_>>().join(" "), tail_key, ids_key }
}

#[derive(Clone)]
struct Entry {
    /// [pos] у одиночной команды, [pos, neg] у пары.
    keys: Vec<String>,
    verbs: Vec<String>,
    tail_key: String,
    ids_key: String,
    tail: String,
    label: String,
    active: bool,
    vtype: i32,
    /// Пользователь развязал пару: автоматически больше не связывать.
    split: bool,
    /// Для приращения: ключ (keys[0]) строки-установки, с которой оно связано.
    link_to: Option<String>,
    /// "auto" — связь ищется автоматически, "manual" — выбрана вручную, "none" — отвязано вручную.
    link_mode: String,
    /// Шаг приращения по умолчанию (для пар «+ / -»), %.
    step: f64,
}

impl Entry {
    fn paired(&self) -> bool {
        self.keys.len() == 2
    }
    /// Приращение: пара с числовым значением («+ / -»).
    fn is_delta(&self) -> bool {
        self.paired() && self.vtype == 1
    }
    /// Установка: одиночная числовая команда («Сделай … 0-100»).
    fn is_set(&self) -> bool {
        !self.paired() && self.vtype == 1
    }
}

struct Raw {
    src: TagSource,
    parts: Parts,
    stem: String,
    used: bool,
}

fn build_entries(state: &AppState, sources: Vec<TagSource>, defs: &[PairDef]) -> Vec<Entry> {
    let def_stems: Vec<(String, String)> =
        defs.iter().map(|d| (stem_of(&d.plus), stem_of(&d.minus))).collect();
    let mut raws: Vec<Raw> = sources
        .into_iter()
        .map(|src| {
            let parts = split_parts(state, &src.cmd_key, &src.phrase);
            let stem = stem_of(&parts.verb);
            Raw { src, parts, stem, used: false }
        })
        .collect();

    // (pos, neg, индекс определения пары)
    let mut pairs: Vec<(usize, usize, Option<usize>)> = Vec::new();

    // 1. Пары, уже сохранённые в SQL: у двух строк одинаковый ResultKey.
    let mut by_result: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, raw) in raws.iter().enumerate() {
        if let Some(b) = &raw.src.binding {
            if !b.split && !b.result_key.is_empty() {
                by_result.entry(b.result_key.clone()).or_default().push(i);
            }
        }
    }
    for idxs in by_result.values() {
        if idxs.len() == 2 {
            let first_role = raws[idxs[0]]
                .src
                .binding
                .as_ref()
                .map(|b| b.role.clone())
                .unwrap_or_default();
            let (pos, neg) = if first_role == "neg" { (idxs[1], idxs[0]) } else { (idxs[0], idxs[1]) };
            let def = def_stems
                .iter()
                .position(|(p, m)| *p == raws[pos].stem && *m == raws[neg].stem);
            pairs.push((pos, neg, def));
        }
    }
    for (pos, neg, _) in &pairs {
        raws[*pos].used = true;
        raws[*neg].used = true;
    }

    // 2. Автоматически: одинаковый хвост + глаголы из dbo.CommandPairs.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, raw) in raws.iter().enumerate() {
        let split = raw.src.binding.as_ref().map_or(false, |b| b.split);
        if !raw.used && !split {
            groups.entry(raw.parts.tail_key.clone()).or_default().push(i);
        }
    }
    let mut auto_pairs: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for idxs in groups.values() {
        let mut taken: Vec<usize> = Vec::new();
        for (di, (plus, minus)) in def_stems.iter().enumerate() {
            if plus.is_empty() || minus.is_empty() {
                continue;
            }
            let p = idxs.iter().copied().find(|&i| !taken.contains(&i) && raws[i].stem == *plus);
            let n = idxs.iter().copied().find(|&i| !taken.contains(&i) && raws[i].stem == *minus);
            if let (Some(p), Some(n)) = (p, n) {
                taken.push(p);
                taken.push(n);
                auto_pairs.push((p, n, Some(di)));
            }
        }
    }
    for (pos, neg, _) in &auto_pairs {
        raws[*pos].used = true;
        raws[*neg].used = true;
    }
    pairs.extend(auto_pairs);

    let mut entries: Vec<Entry> = Vec::new();
    for (pos, neg, di) in &pairs {
        let (p, n) = (&raws[*pos], &raws[*neg]);
        let (label, num) = match di {
            Some(d) => (defs[*d].label.clone(), defs[*d].num),
            None => ("пара".to_string(), false),
        };
        let (active, vtype, link_to, link_mode, step) = match &p.src.binding {
            Some(b) => (
                b.active,
                b.vtype,
                (!b.link_key.is_empty()).then(|| b.link_key.clone()),
                b.link_mode.clone(),
                b.step,
            ),
            None => (true, if num { 1 } else { 0 }, None, "auto".to_string(), DEFAULT_STEP),
        };
        entries.push(Entry {
            keys: vec![p.src.cmd_key.clone(), n.src.cmd_key.clone()],
            verbs: vec![p.parts.verb.clone(), n.parts.verb.clone()],
            tail_key: p.parts.tail_key.clone(),
            ids_key: p.parts.ids_key.clone(),
            tail: p.parts.tail.clone(),
            label,
            active,
            vtype,
            split: false,
            link_to,
            link_mode,
            step,
        });
    }
    for raw in &raws {
        if raw.used {
            continue;
        }
        let (active, vtype, split) = match &raw.src.binding {
            Some(b) => (b.active, b.vtype, b.split),
            None => (true, if raw.src.has_slot { 1 } else { 0 }, false),
        };
        entries.push(Entry {
            keys: vec![raw.src.cmd_key.clone()],
            verbs: vec![raw.parts.verb.clone()],
            tail_key: raw.parts.tail_key.clone(),
            ids_key: raw.parts.ids_key.clone(),
            tail: raw.parts.tail.clone(),
            label: String::new(),
            active,
            vtype,
            split,
            link_to: None,
            link_mode: "auto".to_string(),
            step: DEFAULT_STEP,
        });
    }
    entries.sort_by_key(|e| (e.tail.to_lowercase(), e.verbs[0].to_lowercase()));
    resolve_links(&mut entries);
    place_linked(&mut entries);
    entries
}

/// Приводит связи приращение → установка в порядок: ручные и «отвязанные» сохраняются,
/// остальные ищутся автоматически (у приращения и установки одинаковые узлы цепочки).
fn resolve_links(entries: &mut Vec<Entry>) {
    let set_keys: Vec<(String, String)> = entries
        .iter()
        .filter(|e| e.is_set())
        .map(|e| (e.keys[0].clone(), e.ids_key.clone()))
        .collect();
    for e in entries.iter_mut() {
        if !e.is_delta() {
            e.link_to = None;
            e.link_mode = "auto".to_string();
            continue;
        }
        // Цель, которой больше нет (удалена или перестала быть числовой), — связь пропадает.
        if let Some(target) = &e.link_to {
            if !set_keys.iter().any(|(key, _)| key == target) {
                e.link_to = None;
                if e.link_mode == "manual" {
                    e.link_mode = "auto".to_string();
                }
            }
        }
        match e.link_mode.as_str() {
            "none" => e.link_to = None,
            "manual" if e.link_to.is_some() => {}
            _ => {
                e.link_mode = "auto".to_string();
                e.link_to = set_keys
                    .iter()
                    .find(|(_, ids)| !ids.is_empty() && *ids == e.ids_key)
                    .map(|(key, _)| key.clone());
            }
        }
    }
}

/// Связанное приращение ставится вплотную под свою установку, чтобы между ними была цепь.
fn place_linked(entries: &mut Vec<Entry>) {
    let links: Vec<(String, String)> = entries
        .iter()
        .filter_map(|e| e.link_to.clone().map(|target| (e.keys[0].clone(), target)))
        .collect();
    for (delta_key, target_key) in links {
        let Some(from) = entries.iter().position(|e| e.keys[0] == delta_key) else {
            continue;
        };
        let item = entries.remove(from);
        let Some(mut at) = entries.iter().position(|e| e.keys[0] == target_key) else {
            entries.insert(from, item);
            continue;
        };
        at += 1;
        while at < entries.len() && entries[at].link_to.as_deref() == Some(target_key.as_str()) {
            at += 1;
        }
        entries.insert(at, item);
    }
}

/// Имя тега для KEPServer: без точек, кавычек и «_» в начале.
fn sanitize_tag(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if matches!(c, '.' | '"' | '\\' | '/') { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.trim_start_matches('_').chars().take(256).collect()
}

fn base_name(e: &Entry) -> String {
    let base = sanitize_tag(&e.tail);
    if base.is_empty() {
        sanitize_tag(&e.verbs[0])
    } else {
        base
    }
}

/// Имена для окна: хвост без глагола.
fn display_names(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(base_name).collect()
}

/// Имена тегов для SQL: хвост без глагола; если два разных тега получили одинаковое имя,
/// добавляем глагол (KEPServer требует уникальных имён).
fn tag_names(entries: &[Entry]) -> Vec<String> {
    let bases = display_names(entries);
    let mut count: HashMap<String, usize> = HashMap::new();
    for base in &bases {
        *count.entry(base.clone()).or_default() += 1;
    }
    entries
        .iter()
        .zip(&bases)
        .map(|(e, base)| {
            if count[base] > 1 {
                sanitize_tag(&format!("{} {}", e.verbs[0], e.tail))
            } else {
                base.clone()
            }
        })
        .collect()
}

fn can_join(list: &[Entry], i: usize) -> bool {
    !list[i].paired()
        && list
            .get(i + 1)
            .map_or(false, |next| !next.paired() && next.tail_key == list[i].tail_key)
}

fn to_row(e: &Entry, name: &str, join: bool) -> TagRow {
    let verb = if e.paired() { e.label.clone() } else { e.verbs[0].clone() };
    TagRow {
        cmd_key: e.keys[0].clone().into(),
        verb: verb.into(),
        phrase: name.into(),
        active: e.active,
        vtype: e.vtype,
        paired: e.paired(),
        can_join: join,
        is_delta: e.is_delta(),
        is_set: e.is_set(),
        linked: e.link_to.is_some(),
    }
}

fn same(a: &TagRow, b: &TagRow) -> bool {
    a.cmd_key == b.cmd_key
        && a.verb == b.verb
        && a.phrase == b.phrase
        && a.active == b.active
        && a.vtype == b.vtype
        && a.paired == b.paired
        && a.can_join == b.can_join
        && a.is_delta == b.is_delta
        && a.is_set == b.is_set
        && a.linked == b.linked
}

/// Приводит строки модели в соответствие со списком (число строк должно совпадать).
fn refresh_view(model: &VecModel<TagRow>, entries: &[Entry]) {
    let names = display_names(entries);
    for (i, e) in entries.iter().enumerate() {
        let row = to_row(e, &names[i], can_join(entries, i));
        match model.row_data(i) {
            Some(old) if same(&old, &row) => {}
            Some(_) => model.set_row_data(i, row),
            None => model.push(row),
        }
    }
}

/// Шаг для показа: 5 вместо 5.0, 2,5 вместо 2.500.
fn format_step(step: f64) -> String {
    let text = format!("{:.3}", step);
    text.trim_end_matches('0').trim_end_matches('.').replace('.', ",")
}

pub fn wire_tag_callbacks(app: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let model: Rc<VecModel<TagRow>> = Rc::new(VecModel::default());
    app.set_tag_rows(ModelRc::from(model.clone()));
    let entries: Rc<RefCell<Vec<Entry>>> = Rc::new(RefCell::new(Vec::new()));
    let defs: Rc<RefCell<Vec<PairDef>>> = Rc::new(RefCell::new(Vec::new()));

    // Открыть окно
    {
        let (w, m, s, en, df) = (app.as_weak(), model.clone(), state.clone(), entries.clone(), defs.clone());
        app.on_tags_open(move || {
            let ui = w.unwrap();
            let loaded = repository::load_pair_defs()
                .and_then(|d| repository::load_tag_sources().map(|src| (d, src)));
            match loaded {
                Ok((pair_defs, sources)) => {
                    let list = build_entries(&s.borrow(), sources, &pair_defs);
                    let names = display_names(&list);
                    let rows: Vec<TagRow> = (0..list.len())
                        .map(|i| to_row(&list[i], &names[i], can_join(&list, i)))
                        .collect();
                    let pairs = list.iter().filter(|e| e.paired()).count();
                    let links = list.iter().filter(|e| e.link_to.is_some()).count();
                    ui.set_tags_status(
                        format!("Строк: {}, из них пар: {}, связей приращение → установка: {}", list.len(), pairs, links)
                            .into(),
                    );
                    *df.borrow_mut() = pair_defs;
                    *en.borrow_mut() = list;
                    m.set_vec(rows);
                }
                Err(error) => {
                    crate::historian::log("ERROR", &format!("Не удалось загрузить список тегов: {error}"));
                    en.borrow_mut().clear();
                    m.set_vec(Vec::<TagRow>::new());
                    ui.set_tags_status(format!("Ошибка: {error}").into());
                }
            }
            ui.set_tags_visible(true);
        });
    }

    // «В работе» / тип значения
    {
        let (m, en) = (model.clone(), entries.clone());
        app.on_tag_row_changed(move |index, active, vtype| {
            let mut list = en.borrow_mut();
            if let Some(entry) = list.get_mut(index as usize) {
                entry.active = active;
                entry.vtype = vtype;
            }
            resolve_links(&mut list);
            place_linked(&mut list);
            refresh_view(&m, &list);
        });
    }

    // Связать строку со следующей (вкл/выкл, +/-)
    {
        let (m, en, df) = (model.clone(), entries.clone(), defs.clone());
        app.on_tag_join(move |index| {
            let i = index as usize;
            let mut list = en.borrow_mut();
            if i + 1 >= list.len()
                || list[i].paired()
                || list[i + 1].paired()
                || list[i].tail_key != list[i + 1].tail_key
            {
                return;
            }
            let (a, b) = (list[i].clone(), list[i + 1].clone());
            let defs = df.borrow();
            let (stem_a, stem_b) = (stem_of(&a.verbs[0]), stem_of(&b.verbs[0]));
            let reversed = defs
                .iter()
                .any(|d| stem_of(&d.plus) == stem_b && stem_of(&d.minus) == stem_a);
            let (pos, neg) = if reversed { (b, a) } else { (a, b) };
            let def = defs.iter().find(|d| {
                stem_of(&d.plus) == stem_of(&pos.verbs[0]) && stem_of(&d.minus) == stem_of(&neg.verbs[0])
            });
            let (label, num) = def
                .map(|d| (d.label.clone(), d.num))
                .unwrap_or_else(|| ("пара".to_string(), false));
            let merged = Entry {
                keys: vec![pos.keys[0].clone(), neg.keys[0].clone()],
                verbs: vec![pos.verbs[0].clone(), neg.verbs[0].clone()],
                tail_key: pos.tail_key.clone(),
                ids_key: pos.ids_key.clone(),
                tail: pos.tail.clone(),
                label,
                active: pos.active,
                vtype: if num { 1 } else { pos.vtype },
                split: false,
                link_to: None,
                link_mode: "auto".to_string(),
                step: pos.step,
            };
            list[i] = merged;
            list.remove(i + 1);
            m.remove(i + 1);
            resolve_links(&mut list);
            place_linked(&mut list);
            refresh_view(&m, &list);
        });
    }

    // Развязать пару
    {
        let (m, en) = (model.clone(), entries.clone());
        app.on_tag_split(move |index| {
            let i = index as usize;
            let mut list = en.borrow_mut();
            if i >= list.len() || !list[i].paired() {
                return;
            }
            let e = list[i].clone();
            let make = |n: usize| Entry {
                keys: vec![e.keys[n].clone()],
                verbs: vec![e.verbs[n].clone()],
                tail_key: e.tail_key.clone(),
                ids_key: e.ids_key.clone(),
                tail: e.tail.clone(),
                label: String::new(),
                active: e.active,
                vtype: e.vtype,
                split: true,
                link_to: None,
                link_mode: "auto".to_string(),
                step: e.step,
            };
            list[i] = make(0);
            list.insert(i + 1, make(1));
            let names = display_names(&list);
            m.insert(i + 1, to_row(&list[i + 1], &names[i + 1], false));
            resolve_links(&mut list);
            place_linked(&mut list);
            refresh_view(&m, &list);
        });
    }

    // Связать приращение (строка «+ / -») с установкой (одиночная числовая команда)
    {
        let (w, m, en) = (app.as_weak(), model.clone(), entries.clone());
        app.on_tag_link(move |source, target| {
            let (s, t) = (source as usize, target as usize);
            let mut list = en.borrow_mut();
            if s >= list.len() || t >= list.len() || s == t || !list[s].is_delta() || !list[t].is_set() {
                return;
            }
            let target_key = list[t].keys[0].clone();
            list[s].link_to = Some(target_key);
            list[s].link_mode = "manual".to_string();
            resolve_links(&mut list);
            place_linked(&mut list);
            refresh_view(&m, &list);
            if let Some(ui) = w.upgrade() {
                ui.set_tags_status("Приращение связано с установкой. Не забудьте нажать «Сохранить».".into());
            }
        });
    }

    // Отвязать приращение от установки (автосвязь для него больше не включается)
    {
        let (w, m, en) = (app.as_weak(), model.clone(), entries.clone());
        app.on_tag_unlink(move |index| {
            let i = index as usize;
            let mut list = en.borrow_mut();
            if i >= list.len() || list[i].link_to.is_none() {
                return;
            }
            list[i].link_to = None;
            list[i].link_mode = "none".to_string();
            resolve_links(&mut list);
            refresh_view(&m, &list);
            if let Some(ui) = w.upgrade() {
                ui.set_tags_status("Приращение отвязано. Не забудьте нажать «Сохранить».".into());
            }
        });
    }

    // Приращение по умолчанию: текущий шаг для окошка
    {
        let en = entries.clone();
        app.on_tag_step_value(move |index| -> SharedString {
            let list = en.borrow();
            list.get(index as usize)
                .map(|e| format_step(e.step))
                .unwrap_or_default()
                .into()
        });
    }

    // Приращение по умолчанию: проверить, запомнить и занести в SQL. Пустая строка — успех.
    {
        let (w, en) = (app.as_weak(), entries.clone());
        app.on_tag_step_save(move |index, text| -> SharedString {
            let mut list = en.borrow_mut();
            let Some(entry) = list.get_mut(index as usize) else {
                return "строка не найдена".into();
            };
            if !entry.is_delta() {
                return "шаг задаётся только для пары «+ / -»".into();
            }
            let step = match text.trim().replace(',', ".").parse::<f64>() {
                Ok(v) if v.is_finite() && v > 0.0 && v <= 100_000.0 => (v * 1000.0).round() / 1000.0,
                _ => return "введите положительное число, например 5 или 2,5".into(),
            };
            entry.step = step;
            let keys = entry.keys.clone();
            if let Err(error) = repository::save_step(&keys, step) {
                crate::historian::log("ERROR", &format!("Не удалось сохранить шаг приращения: {error}"));
                return format!("ошибка записи в SQL: {error}").into();
            }
            crate::historian::log("INFO", &format!("Приращение по умолчанию {} для {}", format_step(step), keys[0]));
            if let Some(ui) = w.upgrade() {
                ui.set_tags_status(format!("Приращение по умолчанию: {} %", format_step(step)).into());
            }
            "".into()
        });
    }

    // Сохранить
    {
        let (w, en) = (app.as_weak(), entries.clone());
        app.on_tags_save(move || {
            let ui = w.unwrap();
            let list = en.borrow();
            let names = tag_names(&list);
            let mut items: Vec<TagBinding> = Vec::new();
            for (e, name) in list.iter().zip(names) {
                let mode = match e.vtype {
                    0 => "bit",
                    2 => "text",
                    _ => {
                        if e.paired() {
                            "delta"
                        } else {
                            "set"
                        }
                    }
                };
                for (n, key) in e.keys.iter().enumerate() {
                    let role = if !e.paired() {
                        "single"
                    } else if n == 0 {
                        "pos"
                    } else {
                        "neg"
                    };
                    items.push(TagBinding {
                        cmd_key: key.clone(),
                        tag_name: name.clone(),
                        vtype: e.vtype,
                        active: e.active,
                        role,
                        result_key: e.keys[0].clone(),
                        split: e.split,
                        value_mode: mode,
                        link_key: e.link_to.clone().unwrap_or_default(),
                        link_mode: if e.is_delta() { e.link_mode.clone() } else { "auto".to_string() },
                        step: e.step,
                    });
                }
            }
            match repository::save_tag_bindings(&items) {
                Ok((tags, active)) => {
                    crate::historian::log(
                        "INFO",
                        &format!("Теги OPC сохранены: тегов={tags}, в работе={active}"),
                    );
                    ui.set_tags_status(format!("Сохранено: тегов {tags}, в работе {active}").into());
                }
                Err(error) => {
                    crate::historian::log("ERROR", &format!("Не удалось сохранить теги: {error}"));
                    ui.set_tags_status(format!("Ошибка сохранения: {error}").into());
                }
            }
        });
    }
}
