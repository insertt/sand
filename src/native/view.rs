//! Draws the session in the shape of Tern's chat skin (the roles omp's
//! transcript and composer carry, which Tern styles itself), after
//! omp's own TUI: setup as a rail of steps that folds once the agent starts (`--verbose` only),
//! then the transcript as omp lays it out (your messages as cards, each reply
//! a column of its text and thoughts, tools as blocks between replies, reads
//! in a row on one line, commands as runs with their foot, the turn's usage
//! closing its last reply), and in the dock the plan, a working line that
//! stops the turn, what waits its turn, a context bar, and a floating composer
//! with the tool waiting for permission over its editor and the status line's
//! facts: sandbox (its panel has the API, the MCP servers and the mounts) and
//! branch, then limits on a second line with sand's notifications at its right
//! end, mode, model and cost. A function of the state alone: the SDK sends only
//! what changed.

use std::time::Duration;

use serde_json::{Value, json};
use tern_sdk::ui::{
    self, Bound, ChartCol, ChartKind, ChecklistItem, CodeMark, Extent, IconAction, Node, Phase, Point, Span, Tone,
    ToolButton, ToolPreview, TraceLine, View,
};

use super::commands::{self, SlashCommand};
use super::composer::{Alert, Composer};
use super::files;
use super::git::{DiffBody, FileDiff, Git};
use super::images::{Inline, Preview, Reply, State};
use super::model::{
    Approval, Blocked, Entry, Image, Limits, Permission, Question, Reading, SessionEntry, SessionPicker, Setting,
    Setup, StepStatus, TargetKind, Thought, ToolCall, ToolContent, ToolStatus, Transcript, Turn, TurnUsage,
};
use super::models::{DefaultModel, Tab};
use super::servers::{Server, ServerState};
use crate::activity::{self, Activity};
use crate::mcp::{McpState, McpStatus};
use crate::mounts::{Mode, MountSet};
use crate::runtime::ApiState;

mod agents;
mod inspector;

/// sand's own sheet for its surface: the composer after Tern's omp composer,
/// whose values (sizes, gaps, radii, icon sizes) are copied here from
/// `omp-composer.css` and the surface sheets of Tern 0.9.59 (MIT, © Stencil
/// Labs, Inc.), so that a new Tern moves nothing of sand's.
///
/// Tern's own rules sit in `@scope (.sf-row, .sf-col, .sf-icon, …)`, which
/// wins over a program sheet's at equal specificity, and every row or column
/// without a `gap` prop carries `.gap-none`. So each rule here starts at a
/// node with its kind's class and its role (`.sf-row[data-role='…']` or
/// `.sf[data-role='…']`), a class more than Tern's, and sets every property
/// it relies on rather than inheriting Tern's.
pub const STYLE: &str = r#"
.sf[data-role='sand.inline.image'], .sf[data-role='sand.inline.image'] img {
	max-width: 100%;
	max-height: 360px;
	object-fit: contain;
	object-position: left center;
	cursor: zoom-in;
	border-radius: 10px;
}
/* Tern flattens the dock's root column. Size each row like the composer. */
.sf:is([data-role='sand.composer'], [data-role='sand.composer.alert'], [data-role='sand.notes'],
       [data-role='sand.queue'], [data-role='sand.queue.editing'], [data-role='agent.request'],
       [data-role='omp.hud.todo'], [data-role='omp.working'], [data-role='omp.hud.activity'], [data-role='omp.tray']) {
	width: calc(100% - 24px) !important;
	max-width: var(--rd-composer, 736px) !important;
	min-width: 0;
	margin-inline: auto !important;
	box-sizing: border-box;
}
/* The subagents' tray tucks behind the composer, a little narrower; the
   working line then sits in the status row Tern folds the tray into. */
.sf-col.sf[data-role='omp.tray'] {
	width: calc(100% - 56px) !important;
	max-width: calc(var(--rd-composer, 736px) - 32px) !important;
}
.sf-row[data-role='omp.hud.activity'] .sf[data-role='omp.hud.status'] { flex: 1 1 auto; min-width: 0; }
.sf-row[data-role='omp.hud.activity'] .sf[data-role='omp.working'] { width: 100% !important; }
/* A subagent's row and the line that says it ended open its conversation. */
.sf[data-role='sand.agent'] > .sf-agent-row, .sf-row[data-role='sand.agent.ended'] { cursor: pointer; }
.sf[data-role='sand.agent']:hover > .sf-agent-row { background: var(--fill-2); }
/* The floating composer: a card at the bottom of the column, the editor over a
   bar of chips, measured as Tern measures omp's in the floating chat. */
.sf-col[data-role='sand.composer'] {
	margin-bottom: 10px !important;
	padding: 14px 12px 10px 18px;
	gap: 8px;
	border-radius: 22px;
	/* omp's face, as Tern draws omp's editor card: `--bg-6` at 88% over a
	   frosted blur (solid under more contrast), Tern's rim and pop shadow. */
	position: relative;
	isolation: isolate;
	background: var(--composer-face);
	backdrop-filter: var(--composer-filter);
	-stencil-rim: var(--rim);
	-stencil-backdrop-sense: auto;
	--composer-shadow: var(--pop-shadow);
	box-shadow: var(--composer-shadow);
	transition: box-shadow 0.3s var(--ease);
	/* One font for the chips and the status line, as omp's: the input's is larger. */
	--sand-fs: 12px;
	font-family: var(--sans);
	font-size: var(--sand-fs);
}
/* Busy content under the card: Tern's deeper shadow, as for omp's. */
.sf-col[data-role='sand.composer']:-stencil-backdrop-busy { --composer-shadow: var(--pop-shadow-busy); }
/* omp's light-theme sheen at the top left. */
.sf-col[data-role='sand.composer']::before {
	content: '';
	position: absolute;
	inset: 0;
	border-radius: inherit;
	pointer-events: none;
	z-index: -1;
	background: light-dark(radial-gradient(120% 90% at 22% -30%, var(--composer-specular), transparent 55%), none);
}
/* An empty chat: a roomier card, as omp's while its welcome shows. */
.sf-fresh .sf-col[data-role='sand.composer'] { padding: 18px 14px 12px 22px; border-radius: 26px; }
.sf-fresh .sf-col[data-role='sand.composer'] > .sf-editor.sf { min-height: 66px; }
/* The input: on the card itself, 14px on 22px lines as omp's. */
.sf-col[data-role='sand.composer'] > .sf-editor.sf {
	min-height: 22px;
	padding: 0 !important;
	border-radius: 0;
	font-family: var(--sans) !important;
	font-size: 14px !important;
	line-height: 22px !important;
	letter-spacing: -0.006em;
	--sf-lh: 22px;
	background: transparent !important;
	box-shadow: none !important;
}
.sf-col[data-role='sand.composer'] > .sf-editor.sf .sf-ed-ph { color: var(--t3); }

/* The context bar: Tern draws omp's meter on the card's top edge by its role. */
.sf-meter[data-role='omp.composer.context'] { cursor: pointer; }
/* Its figures stand over the card: room for them under what is above it. */
.sf-col[data-role='sand.composer']:has(> .sf-meter[data-role='omp.composer.context']) { margin-top: 10px !important; }
.sf-col[data-role='omp.tray'] + .sf-col[data-role='sand.composer']:has(> .sf-meter[data-role='omp.composer.context']) {
	margin-top: 16px !important;
}
.sf-text[data-role='omp.context.used'], .sf-text[data-role='omp.context.room'] {
	color: var(--t3);
	font: 13px/28px var(--sans);
	font-variant-numeric: tabular-nums;
}
.sf-text[data-role='omp.context.used'] .sf-t-strong { color: var(--t1); font: 600 28px/28px var(--sans); letter-spacing: -0.03em; }
.sf-col[data-role='omp.context'] > .sf-meter { margin: 10px 0 12px; }
/* What fills the context: a row a kind, its share at the right. */
.sf-col[data-role='sand.context.rows'] { gap: 0; }
.sf-row[data-role='sand.context.row'] { gap: 8px; min-height: 30px; align-items: center; font: 13px/1.4 var(--sans); }
.sf-row[data-role='sand.context.row'] + .sf-row[data-role='sand.context.row'] { border-top: 1px solid var(--l1); }
.sf[data-role='sand.context.name'] { color: var(--t1); }
.sf:is([data-role='sand.context.tokens'], [data-role='sand.context.share']) {
	color: var(--t3);
	font-variant-numeric: tabular-nums;
	text-align: right;
}
.sf[data-role='sand.context.share'] { min-width: 52px; }
.sf[data-role='sand.context.note'] { margin-top: 10px; color: var(--t3); font: 12px/1.45 var(--sans); }

/* The bar: the model, effort and mode chips, the auto-approve toggle, the cost
   and send, as omp's: flat 24px chips on the card's own fill. */
.sf-row[data-role='sand.composer.bar'] {
	gap: 6px;
	min-width: 0;
	min-height: 32px;
	margin: 2px -2px 0 -8px;
	align-items: center;
	font: var(--sand-fs)/1.3 var(--sans);
}
/* What the bar's folding cut, gone, as from omp's. */
.sf-row[data-role='sand.composer.bar'] .sf-cut { display: none !important; }
/* Tern's own chips, 28px as the floating chat draws omp's. */
.sf-row[data-role='sand.composer.bar'] > :is(.sf-place, .sf-tags) { height: 28px; font-size: 12px; }
/* Every chip on one centre line. */
.sf-row[data-role='sand.composer.bar'] > .sf {
	flex: none;
	align-self: center !important;
	margin-top: 0 !important;
	margin-bottom: 0 !important;
}
/* The model, as omp's: one 28px pill ringed in --l2, Tern's effort ring
   leading it, then the model's name and chevron, the picker's button flat
   inside. Hovered, it fills and its ring darkens. */
.sf-row.sf[data-role='sand.composer.model'] {
	flex: 0 1 auto;
	min-width: 0;
	height: 28px;
	box-sizing: border-box;
	gap: 6px;
	padding: 0 9px 0 10px;
	border-radius: 999px;
	background: none;
	box-shadow: inset 0 0 0 1px var(--l2);
	font: 500 13px/1 var(--sans);
	letter-spacing: -0.003em;
	white-space: pre;
	color: var(--t1);
	transition: background-color 0.15s var(--ease), box-shadow 0.15s var(--ease), scale 0.3s var(--out);
}
.sf-row.sf[data-role='sand.composer.model']:hover {
	background: var(--fill-2);
	box-shadow: inset 0 0 0 1px var(--l3);
	transition-duration: 0s;
}
.sf-row.sf[data-role='sand.composer.model']:active { scale: 0.97; }
.sf-row.sf[data-role='sand.composer.model.pick'] {
	height: 28px;
	min-width: 0;
	display: inline-flex;
	align-items: center;
	gap: 5px;
	padding: 0;
	border-radius: 0;
	background: none !important;
	box-shadow: none !important;
	font: inherit;
	letter-spacing: inherit;
	white-space: nowrap;
	color: inherit;
}
.sf-row.sf[data-role='sand.composer.model.pick'] > .sf-icon,
.sf-row.sf[data-role='sand.composer.model.pick'] > .sf-icon .ico {
	flex: none;
	width: 13px;
	height: 13px;
	color: var(--t3);
}
.sf-row.sf[data-role='sand.composer.model.pick'] > .sf-text {
	overflow: hidden;
	text-overflow: ellipsis;
}
.sf-overlay.sf[data-role='sand.models'] > .sf-ov-card {
	width: min(560px, calc(100vw - 32px));
	border-radius: 14px;
	padding: 0;
	overflow: hidden;
}
.sf-row.sf[data-role='sand.models.frame'] { gap: 0; min-height: 0; align-items: stretch; }
.sf-col.sf[data-role='sand.models.body'] { flex: 1 1 0; gap: 0; min-width: 0; min-height: 0; }
/* The tabs, a column of icons: the favourites' star, then each provider's logo. */
.sf-col.sf[data-role='sand.models.tabs'] {
	flex: none;
	gap: 4px;
	padding: 6px;
	border-right: 1px solid var(--l2);
}
.sf-row.sf[data-role='sand.models.tab'] {
	flex: none;
	justify-content: center;
	width: 32px;
	height: 32px;
	padding: 0;
	border-radius: 8px;
	color: var(--t3);
	cursor: pointer;
}
.sf-row.sf[data-role='sand.models.tab'] .ico { width: 17px; height: 17px; }
.sf-row.sf[data-role='sand.models.tab']:hover { background: var(--fill-2); color: var(--t1); }
.sf-row.sf[data-role='sand.models.tab'][data-tone] { background: var(--fill-3); color: var(--t1); }
.sf-row.sf[data-role='sand.models.search'],
.sf-row.sf[data-role='sand.models.reasoning'] {
	flex: none;
	gap: 10px;
	padding: 0 14px;
	height: 36px;
	color: var(--t2);
	font: 500 13px/1.3 var(--sans);
}
.sf-row.sf[data-role='sand.models.search'] { border-bottom: 1px solid var(--l2); }
.sf-row.sf[data-role='sand.models.search'] > .sf-text {
	overflow: hidden;
	white-space: pre;
	border-right: 1px solid var(--t2);
}
.sf-row.sf[data-role='sand.models.search'] > .sf-text:has(.sf-t-muted) {
	border-right: none;
	border-left: 1px solid var(--t2);
	padding-left: 1px;
}
/* One height for every tab, so that the tabs stay put as they are clicked. */
.sf[data-role='sand.models.list'] { flex: 0 1 auto; height: 234px; padding: 4px 8px 6px; min-height: 0; box-sizing: border-box; overflow-y: auto; }
.sf[data-role='sand.models.choice'] {
	position: relative;
	min-height: 28px;
	padding: 0 34px 0 10px;
	border-radius: 7px;
	font: 500 13px/1.3 var(--sans);
}
.sf[data-role='sand.models.choice'] > .sf-item-field { flex: 0 1 auto; }
/* The star at the row's end: gold for a favourite, else faint until hovered. */
.sf-row.sf[data-role='sand.models.star'] {
	position: absolute;
	right: 4px;
	top: calc(50% - 12px);
	justify-content: center;
	width: 24px;
	height: 24px;
	padding: 0;
	border-radius: 6px;
	color: var(--t4);
	cursor: pointer;
}
.sf-row.sf[data-role='sand.models.star'] .ico { width: 14px; height: 14px; }
.sf-row.sf[data-role='sand.models.star']:hover { background: var(--fill-3); color: var(--t1); }
.sf[data-role='sand.models.choice']:hover { background: var(--fill-2); }
.sf[data-role='sand.models.choice'] > .sf-item-detail {
	min-width: 0;
	overflow: hidden;
	text-overflow: ellipsis;
	white-space: nowrap;
	font: 400 12px/1.3 var(--sans);
	color: var(--t2);
}
.sf-row.sf[data-role='sand.models.reasoning'] { position: relative; border-top: 1px solid var(--l2); }
.sf[data-role='sand.models.slider'] { min-width: 0; }
.sf[data-role='sand.models.slider'] .sf-slider-value,
.sf[data-role='sand.models.slider'] .sf-slider-bubble { display: none; }
.sf.sf-slider.ticked[data-role='sand.models.slider'] .sf-slider-track {
	padding: 6px 8px 12px;
	border-radius: 999px;
	background: var(--fill-2);
	box-shadow: inset 0 0 0 1px var(--l2);
}
.sf[data-role='sand.models.slider'] .sf-slider-rail { background: transparent; }
.sf[data-role='sand.models.slider'] .sf-slider-fill {
	top: calc(50% + 3px);
	transform: translateY(-50%);
	height: 22px;
	margin-left: -8px;
	padding-right: 16px;
	box-sizing: content-box;
	border-radius: 999px;
	background: linear-gradient(105deg, #718ded, #00aeb9);
}
.sf[data-role='sand.models.slider'] .sf-slider-tick { width: 3px; height: 3px; border-radius: 50%; }
.sf[data-role='sand.models.slider'] .sf-slider-thumb { opacity: 0; }
.sf-row.sf[data-role='sand.models.level'] {
	position: absolute;
	left: calc(50% + 14px);
	transform: translateX(-50%);
	pointer-events: none;
	background: var(--bg-6);
	gap: 6px;
	padding: 3px 8px;
	border-radius: 999px;
	box-shadow: inset 0 0 0 1px var(--l3);
	font: 500 11px/1 var(--sans);
	color: var(--t1);
}
.sf-row.sf[data-role='sand.models.level'] > .sf-effort { width: 11px; height: 11px; }
.sf-row.sf[data-role='sand.models.default'] {
	flex: none;
	gap: 10px;
	height: 36px;
	padding: 0 8px 0 14px;
	border-top: 1px solid var(--l2);
	font: 400 12px/1.3 var(--sans);
}
.sf-row.sf[data-role='sand.models.default'] > .sf-text { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
/* The effort: Tern's ring, 13px, leading the model's pill; a click on it
   opens the efforts' panel. Hovered or open, a --l2 halo as omp's. */
.sf-row.sf[data-role='sand.composer.effort'] {
	position: relative;
	flex: none;
	width: 13px;
	height: 13px;
	gap: 0;
	padding: 0;
	border-radius: 50%;
	cursor: pointer;
	transition: box-shadow 0.15s var(--ease);
}
.sf-row.sf[data-role='sand.composer.effort']:is(:hover, [data-tone]) { box-shadow: 0 0 0 3px var(--l2); transition-duration: 0s; }
.sf-row.sf[data-role='sand.composer.effort']:hover .sf-eff .track { stroke: var(--l4); }
.sf-row.sf[data-role='sand.composer.effort'] > .sf-effort.sf { flex: none; width: 13px; height: 13px; pointer-events: none; }
/* Its panel: a row per level, led by that level's ring as the chip's, the
   one in force highlighted. */
/* The role is on the node that covers the layer; Tern sizes its card
   (`.sf-overlay.sz-sm .sf-ov-card`, 320px). Here the card is as wide as
   its widest level. */
.sf-overlay.sf[data-role='sand.effort'] > .sf-ov-card { width: max-content; }
.sf-col[data-role='sand.effort.levels'] { gap: 1px; padding: 2px; }
/* Every row as wide as the widest, so each highlight spans the card. */
.sf-row.sf[data-role='sand.effort.choice'] {
	align-self: stretch;
	gap: 10px;
	height: 30px;
	padding: 0 12px 0 10px;
	border-radius: 6px;
	font: 13px/1 var(--sans);
	white-space: pre;
	color: var(--t2);
	cursor: pointer;
	transition: background-color 0.15s var(--ease), color 0.15s var(--ease);
}
.sf-row.sf[data-role='sand.effort.choice'] > .sf-effort.sf { flex: none; width: 14px; height: 14px; }
.sf-row.sf[data-role='sand.effort.choice']:hover { background: var(--fill-2); color: var(--t1); transition-duration: 0s; }
.sf-row.sf[data-role='sand.effort.choice'][data-tone] { background: var(--fill-3); color: var(--t1); }
/* The permissions: a shield, a 24px ringed disc centred on the bar; amber,
   tinted, while the agent or host actions ask less. */
.sf-button.sf[data-role='sand.composer.access'] {
	flex: none;
	align-self: center !important;
	width: 24px !important;
	height: 24px !important;
	min-width: 0 !important;
	padding: 0 !important;
	margin: 0 !important;
	justify-content: center;
	border-radius: 999px !important;
	background: none;
	box-shadow: inset 0 0 0 1px var(--l2) !important;
	color: var(--t3);
	transition: background-color 0.15s var(--ease), box-shadow 0.15s var(--ease), color 0.15s var(--ease);
}
.sf-button.sf[data-role='sand.composer.access'] :is(.ico, .sf-btn-ic) { width: 13px !important; height: 13px !important; margin: 0 !important; }
.sf-button.sf[data-role='sand.composer.access']:is(:hover, [aria-pressed='true'], .on) {
	background: var(--fill-2);
	box-shadow: inset 0 0 0 1px var(--l3) !important;
	color: var(--t1);
	transition-duration: 0s;
}
.sf-button.sf[data-role='sand.composer.access'][data-tone] {
	background: color-mix(in srgb, var(--tc) 14%, transparent);
	box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--tc) 35%, transparent) !important;
	color: var(--tc);
}
.sf-button.sf[data-role='sand.composer.access'][data-tone]:is(:hover, [aria-pressed='true'], .on) {
	background: color-mix(in srgb, var(--tc) 22%, transparent);
	color: var(--tc);
}
/* Its panel: the agent's modes and host access side by side, each a column
   under a small head, its choices 28px rows with a dot at the one in force. */
/* The card (Tern's `.sf-ov-card`, inside the node with the role) as wide as
   the two columns, not Tern's `md` 480px; Tern keeps it inside the pane. */
.sf-overlay.sf[data-role='sand.access'] > .sf-ov-card { width: max-content; }
.sf-row[data-role='sand.access.columns'] { gap: 6px; padding: 2px; min-width: 0; box-sizing: border-box; }
/* Each column as wide as its longest choice (narrower only in a narrow pane),
   both as tall as the taller, so the rule between them runs the card's height. */
.sf-col[data-role='sand.access.column'] { flex: 0 1 auto; gap: 1px; min-width: 0; }
.sf-col[data-role='sand.access.column'] + .sf-col[data-role='sand.access.column'] {
	padding-left: 6px;
	box-shadow: inset 1px 0 0 var(--l1);
}
.sf[data-role='sand.access.head'] { padding: 4px 8px 6px; font: 500 11.5px/1 var(--sans); color: var(--t3); }
.sf[data-role='sand.access.only'] { padding: 6px 8px; font: 13px/1.3 var(--sans); }
.sf-row.sf[data-role='sand.access.choice'] {
	gap: 8px;
	height: 28px;
	padding: 0 10px 0 8px;
	border-radius: 6px;
	min-width: 0;
	font: 13px/1 var(--sans);
	white-space: pre;
	color: var(--t2);
	cursor: pointer;
	transition: background-color 0.15s var(--ease), color 0.15s var(--ease);
}
/* A label too long for its column ends in an ellipsis, inside the card. */
.sf-row.sf[data-role='sand.access.choice'] > .sf-text.sf { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
.sf-row.sf[data-role='sand.access.choice']:hover { background: var(--fill-2); color: var(--t1); transition-duration: 0s; }
.sf-row.sf[data-role='sand.access.choice'][data-tone] { color: var(--t1); }
.sf[data-role='sand.access.dot'] { flex: none; width: 8px; font-size: 8px; color: var(--accent); }

/* The cost, as omp's: 12px in --t4; a click opens the usage panel. Before
   any cost, a gauge in its place. */
.sf[data-role='sand.composer.usage'] {
	flex: none;
	height: 28px;
	display: inline-flex;
	align-items: center;
	padding: 0 6px 0 4px;
	border-radius: 999px;
	font: 12px/1 var(--sans);
	font-variant-numeric: tabular-nums;
	white-space: pre;
	color: var(--t4);
	cursor: pointer;
	transition: background-color 0.15s var(--ease), color 0.15s var(--ease);
}
.sf[data-role='sand.composer.usage']:hover { background: var(--fill-2); color: var(--t1); transition-duration: 0s; }
.sf[data-role='sand.usage.updated'] {
	font: 13px/1.3 var(--sans);
	color: var(--t4);
	font-variant-numeric: tabular-nums;
}
.sf[data-role='omp.usage.reset'] {
	margin-left: auto;
	text-align: right;
	font-variant-numeric: tabular-nums;
	white-space: nowrap;
}
/* The activity's Less/More scale: a heatmap of one row, without the room
   for the labels it has none of. */
.sf[data-role='sand.usage.legend'] .hm > .mls,
.sf[data-role='sand.usage.legend'] .rls { display: none; }
.sf[data-role='sand.composer.usage'] > .sf-icon.sf,
.sf[data-role='sand.composer.usage'] > .sf-icon.sf .ico { width: 13px; height: 13px; }
/* Send and stop: a round button at the bar's end, on the chips' fill and ring. */
.sf-row.sf:is([data-role='sand.composer.send'], [data-role='sand.composer.stop']) {
	width: 32px;
	height: 32px;
	flex: none !important;
	gap: 0;
	justify-content: center !important;
	align-items: center !important;
	padding: 0 !important;
	margin-left: auto !important;
	border-radius: 50% !important;
	background: var(--fill-3);
	box-shadow: none;
	font: 600 13px/1 var(--sans);
	color: var(--t1);
	transition: background-color 0.15s var(--ease), color 0.15s var(--ease), scale 0.3s var(--out);
}
.sf-row.sf:is([data-role='sand.composer.send'], [data-role='sand.composer.stop']):hover {
	background: var(--fill-4);
	color: var(--t1);
	transition-duration: 0s;
}
.sf-row.sf:is([data-role='sand.composer.send'], [data-role='sand.composer.stop']):active { scale: 0.95; }
.sf-row.sf[data-role='sand.composer.send'] .sf-kbd.sf,
.sf-row.sf[data-role='sand.composer.send'] .sf-kbd.sf .kbd {
	min-width: 0;
	height: auto;
	padding: 0;
	border: 0;
	background: transparent;
	box-shadow: none;
	font: 500 15px/1 var(--sans);
	color: inherit;
}
.sf-row.sf[data-role='sand.composer.stop'] {
	color: var(--bad-ink, var(--bad));
	background: var(--bad-tint, color-mix(in srgb, var(--bad) 14%, transparent));
	box-shadow: inset 0 0 0 1px var(--bad-border, color-mix(in srgb, var(--bad) 35%, transparent));
}
.sf-row.sf[data-role='sand.composer.stop']:hover {
	color: var(--bad-ink, var(--bad));
	background: var(--bad-tint-strong, color-mix(in srgb, var(--bad) 22%, transparent));
}
.sf-row.sf[data-role='sand.composer.loading'] { height: 28px; padding: 0 6px; }

/* Where it runs, in the bar as omp's place and git chips are: the sandbox (a
   menu) and, when Tern's chips do not say it, the directory and the branch;
   each a 22px chip in --t3, its icon 12px. */
.sf-row.sf:is([data-role='sand.composer.fact'], [data-role='sand.composer.branch']) {
	flex: 0 1 auto;
	min-width: 0;
	gap: 4px;
	height: 28px;
	padding: 0 5px;
	border-radius: 6px;
	white-space: pre;
	font: 12px/1 var(--sans);
	color: var(--t3);
}
.sf-row.sf:is([data-role='sand.composer.fact'], [data-role='sand.composer.branch']) > .sf-icon.sf,
.sf-row.sf:is([data-role='sand.composer.fact'], [data-role='sand.composer.branch']) > .sf-icon.sf .ico {
	flex: none;
	width: 12px;
	height: 12px;
}
.sf-row.sf[data-role='sand.composer.fact'] > .sf-icon.sf:not([data-tone]) { color: var(--t4); }
.sf-row.sf:is([data-role='sand.composer.fact'], [data-role='sand.composer.branch']) > .sf-text.sf {
	min-width: 0;
	overflow: hidden;
	text-overflow: ellipsis;
	font: inherit;
}
.sf-row.sf[data-role='sand.composer.pull'] {
	flex: 0 1 auto;
	cursor: pointer;
	gap: 4px;
	height: 28px;
	padding: 0 5px;
	border-radius: 6px;
	font: 12px/1 var(--sans);
	white-space: pre;
	color: var(--t2);
}
.sf-row.sf[data-role='sand.composer.pull']:hover { background: var(--fill-2); }
.sf-row.sf[data-role='sand.composer.pull'] > .sf-icon.sf .ico { width: 12px; height: 12px; }
/* The branch: a button, as Tern's own git chip, that opens the changes: its
   icon in --t4, its name in --t2, the count of changes in the warning's ink. */
.sf-row.sf[data-role='sand.composer.branch'] {
	cursor: pointer;
	transition: background-color 0.15s var(--ease), color 0.15s var(--ease);
}
.sf-row.sf[data-role='sand.composer.branch'] > .sf-icon.sf { color: var(--t4); }
.sf-row.sf[data-role='sand.composer.branch'] > .sf-text.sf:not([data-tone]) { max-width: 20ch; color: var(--t2); }
.sf-row.sf[data-role='sand.composer.branch']:hover { background: var(--fill-2); transition-duration: 0s; }
.sf-row.sf[data-role='sand.composer.branch']:active { background: var(--fill-3); }
.sf-row.sf[data-role='sand.composer.branch'] > .sf-text.sf[data-role='sand.composer.branch.count'] {
	margin-left: 1px;
	font-variant-numeric: tabular-nums;
	color: var(--warn-ink, var(--tc));
}
/* The sandbox and the bell: a button and a menu's trigger that sit in the bar as its chips do. */
.sf-button.sf[data-role='sand.composer.sandbox'],
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger {
	display: inline-flex;
	align-items: center;
	gap: 4px;
	width: auto;
	min-width: 0;
	height: 28px;
	padding: 0 5px;
	border-radius: 6px;
	background: transparent;
	box-shadow: none;
	font: var(--sand-fs)/1 var(--sans);
	color: var(--tc, var(--t3));
	transition: background-color 0.15s var(--ease);
}
.sf-button.sf[data-role='sand.composer.sandbox']:is(:hover, [aria-pressed='true'], .on),
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger:hover,
.sf-menu.sf[data-role='sand.notices'].open > .sf-menu-trigger {
	background: var(--fill-2);
	transition-duration: 0s;
}
.sf-button.sf[data-role='sand.composer.sandbox'] { flex: none; }
.sf-button.sf[data-role='sand.composer.sandbox'] :is(.ico, .sf-btn-ic) { flex: none; width: 12px; height: 12px; margin: 0; }
.sf-button.sf[data-role='sand.composer.sandbox'] .sf-btn-label { font: inherit; color: inherit; }
/* The sandbox alone is its icon; while it is not ready, what it is doing too. */
.sf-button.sf[data-role='sand.composer.sandbox'].only-ic { justify-content: center; gap: 0; width: 28px; padding: 0; }
/* Its panel: what it can do at the head's right, then a list under each small head. */
.sf-row[data-role='sand.sandbox.actions'] { gap: 6px; }
.sf-col[data-role='sand.sandbox.list'] { gap: 1px; min-width: 0; }
.sf[data-role='sand.sandbox.head'] { padding: 8px 8px 4px; font: 500 11.5px/1 var(--sans); color: var(--t3); }
.sf-row.sf:is([data-role='sand.sandbox.row'], [data-role='sand.sandbox.mount']) {
	gap: 10px;
	min-width: 0;
	padding: 6px 8px;
	border-radius: 6px;
	color: var(--t2);
}
.sf-row.sf:is([data-role='sand.sandbox.row'], [data-role='sand.sandbox.mount']) > .sf-icon.sf { flex: none; }
.sf-col[data-role='sand.sandbox.what'] { flex: 1 1 0; gap: 2px; min-width: 0; }
.sf-col[data-role='sand.sandbox.what'] > .sf-text.sf { font: 13px/1.3 var(--sans); overflow-wrap: anywhere; }
.sf-col[data-role='sand.sandbox.what'] > .sf-text.sf + .sf-text.sf { font-size: 12px; }
/* A mount lights up under the pointer. Its chips keep their size; a path too
   long for the rest ends in an ellipsis, whole in the tooltip. */
.sf-row.sf[data-role='sand.sandbox.mount'] { transition: background-color 0.15s var(--ease), color 0.15s var(--ease); }
.sf-row.sf[data-role='sand.sandbox.mount']:hover { background: var(--fill-2); color: var(--t1); transition-duration: 0s; }
.sf-row.sf[data-role='sand.sandbox.mount'] > .sf-text.sf {
	flex: 1 1 0;
	min-width: 0;
	overflow: hidden;
	text-overflow: ellipsis;
	white-space: nowrap;
	font: 13px/1.3 var(--sans);
}
.sf-row.sf[data-role='sand.sandbox.mount'] > .sf-badge { flex: none; }
/* sand's notifications: a bell just left of the cost, in the tone of the most
   pressing one; one waiting on you pulses until it is seen to. */
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger {
	padding: 0 6px;
	border-radius: 11px;
	font: 500 11px/1 var(--sans);
	font-variant-numeric: tabular-nums;
}
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger.only-ic { justify-content: center; gap: 0; width: 28px; padding: 0; }
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger :is(.ico, .sf-btn-ic) { flex: none; width: 13px; height: 13px; margin: 0; }
.sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger .sf-btn-label { font: inherit; color: inherit; }
.sf-menu.sf[data-role='sand.notices'][data-tone='warning'] > .sf-menu-trigger {
	animation: sand-pulse 1.6s ease-in-out infinite;
}
.sf-still .sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger,
.sf-paused .sf-menu.sf[data-role='sand.notices'] > .sf-menu-trigger { animation: none; }
@keyframes sand-pulse {
	0%, 100% { box-shadow: 0 0 0 1px color-mix(in srgb, var(--tc) 55%, transparent); }
	50% { box-shadow: 0 0 0 4px color-mix(in srgb, var(--tc) 25%, transparent); }
}

/* The composer sits at the pane's bottom: its menus open upward, over the chip. */
.sf-col[data-role='sand.composer'] .sf-menu > .sf-menu-pop {
	top: auto !important;
	bottom: calc(100% + 4px) !important;
	max-height: 60vh;
	overflow-y: auto;
}

/* Keep Close reachable even when a command printed many lines. */
.sf-col[data-role='sand.failure.body'] {
	max-height: 36vh;
	overflow-y: auto;
	min-width: 0;
	font: 13px/1.45 var(--sans);
}
/* Long URLs and identifiers should wrap inside the notification. */
.sf:is([data-role='sand.notes'], [data-role='sand.composer.alert'], [data-role='agent.request']) .sf-text {
	min-width: 0;
	overflow-wrap: anywhere;
}
/* Over the composer: sand's notes, what waits its turn and the working line. */
.sf:is([data-role='sand.notes'], [data-role='sand.queue'], [data-role='sand.queue.editing'], [data-role='sand.composer.alert'],
       [data-role='agent.request'], [data-role='omp.working']) {
	margin-bottom: 6px !important;
}
.sf:is([data-role='sand.notes'], [data-role='sand.queue'], [data-role='sand.queue.editing'], [data-role='sand.composer.alert']) {
	padding: 6px 10px;
	border-radius: 10px;
	background: var(--l2);
	font: 12.5px/1.4 var(--sans);
}
.sf-row[data-role='omp.queue.item'], .sf-row[data-role='sand.queue.editing'] > .sf-text { min-width: 0; }
.sf-row[data-role='sand.queue.paused'] { margin-top: 6px; }
.sf-row[data-role='omp.working'] {
	padding: 0 4px !important;
}
/* Keep the alert aligned with the other dock notifications. */
.sf-row[data-role='sand.composer.alert'] {
	padding: 4px 4px 4px 10px;
	background: color-mix(in srgb, var(--tc) 12%, transparent);
	box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--tc) 30%, transparent);
	animation: sand-alert-in 160ms ease-out;
}
.sf-row[data-role='sand.composer.alert'] > .sf-text { color: var(--t1); }
@keyframes sand-alert-in {
	from { opacity: 0; transform: translateY(4px); }
}
/* A tool waiting for permission, over the editor as omp asks: set apart from it by a hairline. */
.sf-col[data-role='sand.approval'] {
	padding: 2px 0 10px;
	gap: 8px !important;
	border-bottom: 1px solid color-mix(in srgb, var(--t1) 10%, transparent);
	font: 13px/1.4 var(--sans);
}
.sf[data-role='omp.approval.details'] { font: 12px/1.3 var(--mono); }
.sf-col[data-role='sand.approval'] .sf-row[data-role='omp.actions'] { gap: 8px; }
/* Room under the last turn, so that its footer clears the floating composer. Padding, not a
   block: to Tern a block after a call says the agent went on, which folds the call while it runs. */
.sf-main:not(.sf-fresh) { padding-bottom: calc(20px + 2 * var(--sf-lh, 18px)) !important; }

/* The header, as omp's: the logo beside the name in large type, the versions under it. */
.sf-col[data-role='sand.header'] { padding: 28px 0 20px; text-align: center; }
.sf-row[data-role='sand.header.lockup'] { gap: 14px !important; }
.sf[data-role='sand.header.logo'], .sf[data-role='sand.header.logo'] :is(svg, .ico) {
	width: 48px !important;
	height: 48px !important;
	font-size: 48px !important;
	color: var(--t1);
}
.sf-row[data-role='sand.header.lockup'] > .sf-col { align-items: flex-start; gap: 0 !important; }
.sf[data-role='sand.header.wordmark'] { font: 700 36px/1.05 var(--sans); color: var(--t1); letter-spacing: -0.02em; }
.sf[data-role='sand.header.version'] { font: 12px/1.4 var(--sans); color: var(--t3); }
.sf-col[data-role='sand.header'] .sf[data-role='agent.where'] { font: 12.5px/1.4 var(--sans); }
/* The keys under them: centered too, where Tern's omp sheet left-aligns the line in its box. */
.sf[data-role='omp.welcome.tip'] { align-self: center; margin-inline: auto !important; text-align: center; }
/* The welcome card's session buttons: centered as the header, roomier than a small button. */
.sf[data-role='agent.starters'] { gap: 10px !important; justify-content: center; }
.sf[data-role='agent.starters'] > .sf-button {
	padding: 7px 14px !important;
	gap: 8px;
	border-radius: 10px !important;
}
/* The Continue's model logo at the size of the other icons: a button does not bound a provider's. */
.sf[data-role='agent.starters'] > .sf-button.sf > :is(.ico, .sf-btn-ic) { width: 14px !important; height: 14px !important; margin: 0 !important; }

/* A tool's head: its label centered on its icon, however many lines it takes. */
.sf-tool > .sf-tool-head { align-items: center; }
.sf-tool > .sf-tool-head > :is(.sf-tool-ic, .sf-tool-line, .sf-tool-time, .sf-tool-st, .sf-chev) { align-self: center; }
.sf-tool > .sf-tool-head > .sf-tool-ic { display: inline-flex; align-items: center; }
"#;

/// The composer's id: region `dock`, then `composer`, then `input`.
pub const EDITOR: &str = "dock.composer.input";

/// The composer's id, which the nodes in it are named under.
const COMPOSER: &str = "dock.composer";
/// The permissions' shield, which its panel floats over.
const ACCESS: &str = "dock.composer.bar.access";
/// The sandbox's icon, which its panel floats over.
const SANDBOX: &str = "dock.composer.bar.where.sandbox";
/// The effort's ring in the model's pill, which its panel floats over.
const EFFORT: &str = "dock.composer.bar.model.effort";

/// Lines of context around a change in a diff.
const CONTEXT: usize = 3;

#[derive(Clone, Debug, PartialEq)]
pub enum QueueAction {
    Edit(usize),
    Move(usize, isize),
    Save,
    Cancel,
    Remove(usize),
    Force(usize),
    Continue,
    Discard,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    /// Tern (or Carly) submits text through the composer.
    Send(String),
    /// The send button.
    Submit,
    /// The stop button.
    Stop,
    /// Shows the conversation of the subagent called so, or the main one again.
    ViewAgent(Option<String>),
    /// Stops the subagent with this session id.
    StopAgent(String),
    /// A click asked for the keys.
    Focus,
    /// Approval buttons on the composer. Never apply them to the next request.
    Answer {
        serial: u64,
        approval: Approval,
    },
    /// A specific ACP option from a Tern notification, tool or composer.
    AnswerTool {
        serial: u64,
        index: usize,
    },
    /// The person folded (`true`) or opened a tool or thought, by node key.
    Toggle(String, bool),
    /// An option of setup's question.
    Choose(usize),
    /// A choice picked in the model or effort chip.
    Pick(Setting, String),
    /// The model picker's menu opened (`true`) or closed.
    ModelMenu(bool),
    OtherModel(String),
    /// A tab of the model picker: the favourites or a provider.
    ModelTab(super::models::Tab),
    /// A star in the model picker: adds the model to the favourites or removes it.
    Favourite(super::models::Model),
    /// Makes the model and effort in use the default for new sessions (`true`), or clears it.
    DefaultModel(bool),
    /// A click on a completion of the draft.
    Complete(usize),
    /// A session picked in the session picker, or highlighted there (the
    /// picker's item: the session's id).
    Session(String),
    HoverSession(String),
    /// The session picker's Resume: the highlighted session, in the harness
    /// (and with the model) it last used.
    ResumeChosen,
    SplitChosen,
    /// The session picker's Switch: continue the highlighted session, another
    /// harness's, in this one.
    SwitchChosen,
    ClosePicker,
    /// Native editing: UTF-16 `[from, to)` of the draft replaced with `text`.
    Edit {
        from: usize,
        to: usize,
        text: String,
        cursor: usize,
        len: usize,
    },
    Undo,
    /// Action against the queue revision visible when the button was drawn.
    Queue(u64, QueueAction),
    DismissNotes,
    /// Dismiss the alert above the composer.
    DismissAlert,
    DismissFailure,
    /// A pasted image taken out of the next message, by its id.
    RemoveImage(u64),
    /// Edit a collapsed paste in an adjacent Tern file block.
    EditPaste(usize),
    /// An image shown full size over the session, and that closed.
    PreviewImage(Preview),
    ClosePreview,
    /// The branch chip: the workspace's changes in a sheet (again, from its
    /// Refresh), and that closed.
    ShowChanges,
    ReadPull,
    CloseChanges,
    Settings(super::settings::Action),
    /// The cost in the bar: the usage panel, and that closed.
    ShowUsage,
    CloseUsage,
    /// The context bar: the window of what fills it, and that closed.
    ShowContext,
    CloseContext,
    /// The welcome card's Continue.
    ContinueLast,
    /// The welcome card's way to the earlier sessions.
    Sessions,
    /// An option of one of sbx's network approvals (approval id, option id).
    Network(String, String),
    /// A host a tool saw blocked, allowed for this sandbox or put away.
    AllowHost(String),
    DismissHost(String),
    /// The person's answer to question `index` (a mount, a host, a command).
    Confirm(usize, super::ConfirmAnswer),
    /// The permissions' panel opened (`true`) or closed.
    AccessMenu(bool),
    /// The sandbox's panel opened (`true`) or closed.
    SandboxMenu(bool),
    /// The effort's panel opened (`true`) or closed.
    EffortMenu(bool),
    /// Host access picked in the permissions' panel: ask first (`None`), or
    /// approve without asking, commands in a Tern pane or not.
    HostAccess(Option<bool>),
    /// Open a login shell in this chat's sandbox in a new Tern split.
    SandboxShell,
    Inspect,
    ReadAgentLog,
    CloseInspector,
    /// A Tern browser over the chat, or in a right split.
    PreviewPort(super::inspector::ports::Binding, bool),
    /// The status's "new image ready": offer the restart on it again.
    OfferImage,
    /// The bell opened: its notifications that waited on the person are read.
    SeenNotices(Vec<String>),
}

/// What the session runs in: what the status line shows besides the agent's own facts.
#[derive(Clone, Debug, Default)]
pub struct Info {
    pub harness: String,
    /// The agent's product name (`Claude Code`).
    pub product: String,
    pub sandbox: String,
    /// The primary workspace as the person knows it (`~/src/app`).
    pub workspace: Option<String>,
    /// The primary workspace's directory on this computer, which sand tells
    /// Tern the pane works in (OSC 7).
    pub workspace_dir: Option<std::path::PathBuf>,
    /// What the sandbox mounts.
    pub mounts: MountSet,
    /// The servers sbx puts behind the sandbox's gateway, as sbx sees them.
    pub mcp: Vec<McpStatus>,
    /// The servers the agent is connected to itself, as it reports them.
    pub agent_mcp: Vec<Server>,
    /// The agent reports its servers, but has not yet: Claude Code does as a turn starts.
    pub mcp_awaited: bool,
    pub api: Option<ApiState>,
    /// The host the API check reaches.
    pub api_host: Option<String>,
    /// The agent reaches its models through Vertex AI, which counts as an API.
    pub vertex: bool,
    /// The workspace's branch and what changed in it.
    pub git: Option<Git>,
    /// The model and effort the host's settings pick, until the agent says.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// A newer image of the sandbox on its way (`new image 31%`), or ready.
    pub image: Option<crate::update::Status>,
    /// The link with which the branch chip opens Tern's git block beside
    /// sand's pane (else sand's sheet).
    pub tern_review: Option<String>,
    /// sand reported the workspace via OSC 7 so Tern can show its directory.
    /// Otherwise sand shows both the directory and the branch itself.
    pub tern_chips: bool,
    /// Tern draws the pane's checkout in the bar (its `checkout` event):
    /// sand's probes stop reading it.
    pub checkout_shown: bool,
    /// Tern draws a tray of subagents over the composer (its `tray` feature).
    pub tern_tray: bool,
    /// What the agent calls itself and its version (ACP's `agentInfo`), once it starts.
    pub agent: Option<(String, String)>,
    /// `--verbose`: setup's log stays in the transcript.
    pub verbose: bool,
    /// Where the sandbox's messages sent are kept, for the composer's ↑ (`prompts`).
    pub prompts: Option<std::path::PathBuf>,
    /// Where sand keeps the person's preferences.
    pub dirs: Option<crate::paths::Dirs>,
}

impl Info {
    fn model<'a>(&'a self, t: &'a Transcript) -> &'a str {
        t.model_name().or(self.model.as_deref()).unwrap_or(self.product.as_str())
    }

    fn effort<'a>(&'a self, t: &'a Transcript) -> Option<&'a str> {
        t.effort_name().or(self.effort.as_deref())
    }
}

pub fn view(t: &Transcript, composer: &Composer, info: &Info) -> View<Msg> {
    View::new()
        .main(ui::col().children(transcript(t, info)))
        .dock(ui::col().children(dock(t, composer, info)))
        .layer(ui::col().children(layer(t, composer, info)))
}

/// The item a list event names: its node id ends in the item's key, `<letter><index>`.
fn item_index(item: &str) -> usize {
    item.rsplit('.').next().and_then(|key| key.get(1..)).and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// What the composer offers to complete the draft with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Completion {
    Command(SlashCommand),
    /// A file or directory (ending in `/`) for the `@` mention at the caret,
    /// which starts at that char.
    File(String, usize),
}

/// The completions of the draft, unless Esc put them away: a `/command`
/// being typed, or the `@` mention at the caret.
pub fn completions(t: &Transcript, composer: &Composer) -> Vec<Completion> {
    if composer.dismissed || composer.has_selection() {
        return Vec::new();
    }
    let mut commands = commands::complete(&composer.draft, &t.commands);
    if t.queue_edit.is_some() {
        // sand's commands run at once: none can wait in the queue.
        commands.retain(|c| !c.builtin);
    }
    if !commands.is_empty() {
        return commands.into_iter().map(Completion::Command).collect();
    }
    let Some((start, query)) = composer.mention() else { return Vec::new() };
    let found = if query == ".." || files::above(&query).is_some() {
        let (dir, listed) = t.above.as_ref().map_or(("", &[][..]), |(dir, listed)| (dir.as_str(), &listed[..]));
        files::complete_above(dir, listed, &query)
    } else {
        files::complete(&t.files, &query)
    };
    found.into_iter().map(|path| Completion::File(path, start)).collect()
}

/// What floats over the session: the completions of a `/command` or an
/// `@` mention being typed, under the caret, and the session picker; and
/// for a while after a long paste, that pasting it again expands it.
fn layer(t: &Transcript, composer: &Composer, info: &Info) -> Vec<Node<Msg>> {
    let mut nodes = floating(t, composer, info);
    if let Some(id) = composer.expand_hint().filter(|_| t.exit_armed.is_none()) {
        nodes.push(ui::toast("Paste again to expand").key(format!("paste-{id}")).ttl(8000u64).into());
    }
    nodes
}

fn floating(t: &Transcript, composer: &Composer, info: &Info) -> Vec<Node<Msg>> {
    if let Some((_, key)) = &t.exit_armed {
        let what = if t.turn == Turn::Setup { "stop setting up" } else { "exit" };
        // As long as the second press is awaited.
        return vec![ui::toast(format!("Press {key} again to {what}")).key("exit").ttl(2000u64).into()];
    }
    if let Some(settings) = &t.settings {
        return vec![settings.view()];
    }
    if let Some(image) = &t.preview {
        return vec![preview(image)];
    }
    if let Some(panel) = &t.inspector {
        return vec![inspector::sheet(t, info, panel)];
    }
    if let Some(changes) = &t.changes {
        return vec![changes_sheet(changes.as_deref(), info)];
    }
    if t.access {
        return vec![access_panel(t)];
    }
    if t.sandbox_open {
        return vec![sandbox_panel(t, info)];
    }
    if let Some(menu) = &t.model_menu {
        return vec![model_panel(t, info, menu)];
    }
    if t.effort_menu {
        return vec![effort_panel(t)];
    }
    if t.usage {
        return vec![usage_panel(t, info)];
    }
    if t.context_open {
        return vec![context_panel(t, info)];
    }
    if let Some(picker) = &t.picker {
        return vec![session_picker(picker, info)];
    }
    let completions = completions(t, composer);
    if completions.is_empty() {
        return Vec::new();
    }
    let selected = composer.pick.min(completions.len() - 1);
    let items = completions.iter().enumerate().map(|(i, completion)| match completion {
        Completion::Command(command) => {
            let label = marked(&format!("/{}", command.name), composer.draft.trim_start());
            let mut item = ui::item(label).key(format!("c{i}"));
            if !command.description.is_empty() {
                // A row is one line high: a line break would run over its
                // neighbours, not end in an ellipsis. The tooltip has it whole.
                item = item.detail(command.description.replace('\n', " ")).title(command.description.clone());
            }
            if let Some(hint) = &command.hint {
                item = item.value(hint.clone());
            }
            if command.builtin {
                item = item.icon("box");
            }
            item
        }
        Completion::File(path, _) => {
            let query = composer.mention().map(|(_, query)| query).unwrap_or_default();
            let icon = if path.ends_with('/') { "folder" } else { "file" };
            ui::item(marked(path, &query)).key(format!("c{i}")).icon(icon)
        }
    });
    let list = ui::list()
        .key("list")
        .selected(format!("layer.complete.list.c{selected}"))
        .max_lines(10)
        .children(items)
        .on_select(|item| Msg::Complete(item_index(item)))
        .on_activate(|item| Msg::Complete(item_index(item)));
    vec![
        ui::overlay()
            .key("complete")
            .role("omp.autocomplete")
            .anchor(ui::Anchor::Caret(EDITOR.to_string()))
            .size("sm")
            .child(list)
            .into(),
    ]
}

/// The toggle in the composer's bar, beside the mode: whether host actions
/// The model, as omp's: one pill, Tern's effort ring leading it (a click on
/// the ring picks the effort, as Tern reads an effort part inside the model's),
/// then the model's picker.
fn model_chip(t: &Transcript, info: &Info) -> Node<Msg> {
    let mut pill = ui::row().key("model").role("sand.composer.model").prop("composerPart", "model").align("center");
    if let Some(effort) = info.effort(t) {
        pill = pill.child(effort_chip(t, effort).prop("composerPart", "effort"));
    }
    let (models, current) = t.choices(Setting::Model);
    let name = info.model(t);
    let icon = model_icon(&info.harness, current.unwrap_or(name), name);
    let mut model = ui::row()
        .key("pick")
        .role("sand.composer.model.pick")
        .align("center")
        .child(ui::icon(icon).key("i"))
        .child(ui::text(name.to_owned()).key("t").prop("wrap", "none"));
    if models.len() > 1 || t.other_harness.is_some() {
        model = model
            .title("Model · click to change")
            .child(ui::icon("chev").key("chev").role("sand.models.chevron"))
            .on_click(Msg::ModelMenu(t.model_menu.is_none()));
    }
    pill.child(model).into()
}

/// What host actions do: ask first, or go ahead without asking, commands in
/// the background or each in a Tern pane (`None`, `Some(false)`, `Some(true)`).
const HOST_ACCESS: [(&str, &str, &str, Option<bool>); 3] = [
    ("host.ask", "Ask first", "each command on this computer and each pane read asks", None),
    ("host.auto", "Approve without asking", "commands run in the background", Some(false)),
    ("host.pane", "Approve, commands in a pane", "each command opens a Tern pane", Some(true)),
];

/// The permissions, as one shield: a click opens the panel that picks what
/// the agent may do without asking and what host actions do. Amber while
/// either asks less.
fn access_button(t: &Transcript) -> Node<Msg> {
    let (_, current) = t.choices(Setting::Mode);
    let lax = current.is_some_and(|mode| mode != "default") || t.auto_approve;
    let host = t.auto_approve.then_some(t.auto_in_pane);
    let host_label = HOST_ACCESS.iter().find(|(.., access)| *access == host).map_or("", |(_, label, ..)| *label);
    let mode = t.mode_name().unwrap_or("set by the agent");
    let button = ui::button("")
        .key("access")
        .role("sand.composer.access")
        .icon(if lax { "shield-alert" } else { "shield" })
        .variant("quiet")
        .size("sm")
        .on(t.access)
        .title(format!("Permissions: {mode} · host actions: {}", host_label.to_lowercase()))
        .on_click(Msg::AccessMenu(!t.access));
    if lax { button.tone("warning").into() } else { button.into() }
}

/// The permissions' panel, over the shield: the agent's modes at the left,
/// host access at the right, each a column of choices with a dot at the
/// one in force. It stays open to set both; a click outside, Esc, or any
/// other control of the composer closes it.
fn access_panel(t: &Transcript) -> Node<Msg> {
    let choice = |key: String, label: &str, on: bool, title: Option<&str>, msg: Msg| -> Node<Msg> {
        let dot = ui::text(if on { "●" } else { "" }).key("dot").role("sand.access.dot");
        let mut row = ui::row()
            .key(key)
            .role("sand.access.choice")
            .align("center")
            .child(dot)
            .child(ui::text(label.to_string()).key("t").prop("wrap", "none"))
            .on_click(msg);
        if on {
            row = row.tone("accent");
        }
        if let Some(title) = title {
            row = row.title(title.to_string());
        }
        row.into()
    };
    let column = |key: &str, head: &str, rows: Vec<Node<Msg>>| {
        ui::col()
            .key(key)
            .role("sand.access.column")
            .child(ui::text(head.to_string()).key("head").role("sand.access.head"))
            .children(rows)
    };
    let (choices, current) = t.choices(Setting::Mode);
    let mut modes: Vec<Node<Msg>> = choices
        .iter()
        .map(|mode| {
            let (value, name) = (&mode.id, &mode.name);
            let on = current == Some(value.as_str());
            choice(format!("m-{value}"), name, on, Some(name), Msg::Pick(Setting::Mode, value.clone()))
        })
        .collect();
    if modes.is_empty() {
        let mode = t.mode_name().unwrap_or("Set by the agent");
        modes.push(ui::text(spans(&[(mode, "muted")])).key("only").role("sand.access.only").into());
    }
    let host = t.auto_approve.then_some(t.auto_in_pane);
    let hosts = HOST_ACCESS
        .iter()
        .map(|(id, label, detail, access)| {
            choice(id.replace('.', "-"), label, *access == host, Some(detail), Msg::HostAccess(*access))
        })
        .collect();
    ui::overlay()
        .key("access")
        .role("sand.access")
        .anchor(ui::Anchor::Node { id: ACCESS.to_string(), above: true })
        // Wide enough for both columns side by side: `sm` cut the host's.
        .size("md")
        .actions(ui::Actions::new().outside("close"))
        .on_action("close", Msg::AccessMenu(false))
        .child(
            ui::row()
                .key("columns")
                .role("sand.access.columns")
                .align("stretch")
                .child(column("agent", "Agent permissions", modes))
                .child(column("host", "Host access", hosts)),
        )
        .into()
}

/// A completion's label with what was typed of it marked, as omp's popup draws it.
fn marked(label: &str, typed: &str) -> Vec<Span> {
    match label.get(..typed.len()).filter(|head| !typed.is_empty() && head.eq_ignore_ascii_case(typed)) {
        Some(head) => {
            let mut parts = vec![Span::new(head).style("mark")];
            parts.extend((label.len() > head.len()).then(|| Span::new(&label[head.len()..])));
            parts
        }
        None => vec![Span::new(label)],
    }
}

fn inline_image(image: &Inline) -> Node<Msg> {
    match &image.state {
        State::Ready(preview) => {
            let mut picture = ui::image()
                .role("sand.inline.image")
                .blob(preview.blob.clone())
                .alt(preview.name.clone())
                .title(format!("{} · click to enlarge", preview.name))
                .on_click(Msg::PreviewImage(preview.clone()));
            if let Some((w, h)) = preview.dims {
                picture = picture.w(w as f64).h(h as f64);
            }
            picture.into()
        }
        State::Failed(reason) => ui::text(format!("{} · {reason}", image.name)).tone("muted").into(),
        _ => ui::text(format!("Loading {}…", image.name)).tone("muted").into(),
    }
}

fn agent_reply(key: String, reply: &Reply, streaming: bool) -> Node<Msg> {
    if reply.images.is_empty() {
        return ui::md(reply.text.clone()).key(key).prop("stream", streaming).into();
    }
    let mut col = ui::col().key(key).gap("sm");
    let mut start = 0;
    for (i, (range, image)) in reply.images.iter().enumerate() {
        let before = &reply.text[start..range.start];
        if !before.trim().is_empty() {
            col = col.child(ui::md(before.to_string()).key(format!("t{i}")));
        }
        col = col.child(inline_image(image).key(format!("i{i}")));
        start = range.end;
    }
    let tail = &reply.text[start..];
    if !tail.trim().is_empty() {
        col = col.child(ui::md(tail.to_string()).key(format!("t{}", reply.images.len())).prop("stream", streaming));
    }
    col.into()
}

/// An image full size over the session, from the blob Tern already holds.
fn preview(image: &Preview) -> Node<Msg> {
    let mut head = image.name.clone();
    let mut picture = ui::image().key("image").alt(image.name.clone()).blob(image.blob.clone());
    if let Some((w, h)) = image.dims {
        head = format!("{head} · {w}×{h}");
        picture = picture.w(f64::from(w)).h(f64::from(h));
    }
    ui::overlay()
        .key("preview")
        .role("sand.preview")
        .anchor(ui::Anchor::Center)
        .size("lg")
        .modal(true)
        .head(head)
        .end(ui::button("Close").key("close").variant("quiet").size("sm").keys(["esc"]).on_click(Msg::ClosePreview))
        .child(picture)
        .into()
}

/// The sessions `/sessions` and `/resume` offer, newest first as the agent
/// lists them, in Tern's picker sheet: sand owns the search, which the keys
/// type into, and the highlight.
fn session_picker(picker: &SessionPicker, info: &Info) -> Node<Msg> {
    let matches = picker.matches();
    // A directory column only when the sessions are not all in one.
    let cwds: std::collections::BTreeSet<_> = picker.sessions.iter().filter_map(|s| s.cwd.as_deref()).collect();
    let items = picker.sessions.iter().map(|session| {
        let mut facts = std::collections::BTreeMap::new();
        if let Some(age) = picker.age(session) {
            facts.insert("updated".to_string(), json!(age));
        }
        if let Some(cwd) = session.cwd.as_deref().filter(|_| cwds.len() > 1) {
            facts.insert("cwd".to_string(), json!(cwd.rsplit('/').find(|p| !p.is_empty()).unwrap_or(cwd)));
        }
        if let Some(model) = &session.model {
            facts.insert("model".to_string(), json!(model));
        }
        if let Some(name) = &session.sandbox {
            facts.insert("sandbox".into(), json!(name));
        }
        if let Some(branch) = &session.branch {
            facts.insert("branch".into(), json!(branch));
        }
        ui::PickerItem {
            facts,
            icon: Some(ui::Icon::from(session_icon(session, info))),
            ..ui::PickerItem::new(session.id.clone(), session.label())
        }
    });
    let mut columns = vec![ui::PickerColumn {
        id: "updated".into(),
        head: Some("Updated".into()),
        format: Some(ui::ColumnFormat::Dim),
        priority: Some(2.0),
        min: None,
    }];
    if picker.sessions.iter().any(|s| s.model.is_some()) {
        columns.push(ui::PickerColumn {
            id: "model".into(),
            head: Some("Model".into()),
            format: Some(ui::ColumnFormat::Dim),
            priority: Some(1.5),
            min: None,
        });
    }
    for (id, name, show) in [
        ("sandbox", "Sandbox", picker.sessions.iter().any(|s| s.sandbox.is_some())),
        ("branch", "Branch", picker.sessions.iter().any(|s| s.branch.is_some())),
    ] {
        if show {
            columns.push(ui::PickerColumn {
                id: id.into(),
                head: Some(name.into()),
                format: Some(ui::ColumnFormat::Dim),
                priority: Some(if picker.all && id == "sandbox" { 2.5 } else { 1.0 }),
                min: None,
            });
        }
    }
    if cwds.len() > 1 {
        columns.push(ui::PickerColumn {
            id: "cwd".into(),
            head: Some("Directory".into()),
            format: Some(ui::ColumnFormat::Dim),
            priority: Some(1.0),
            min: None,
        });
    }
    let hits: std::collections::BTreeMap<_, _> = matches
        .iter()
        .filter(|(_, hits)| !hits.is_empty())
        .map(|(i, hits)| (picker.sessions[*i].id.clone(), hits.clone()))
        .collect();
    let order: Vec<_> = matches.iter().map(|(i, _)| ui::OrderEntry::Item(picker.sessions[*i].id.clone())).collect();
    let action = |id: &str, label: &str, key: &str, primary: bool| ui::PickerAction {
        id: id.into(),
        label: Some(label.into()),
        keys: vec![key.into()],
        primary: primary.then_some(true),
        end: Some(true),
        disabled: (primary && matches.is_empty()).then(|| json!(true)),
        ..ui::PickerAction::default()
    };
    // Another harness's session resumes in that harness, with the model it last
    // used, or switches to this one, which goes on from its transcript.
    let mut actions = vec![action("close", "Close", "esc", false)];
    if picker.all {
        actions.push(action("split", "Open beside", "enter", true));
    } else {
        if picker.chosen().is_some_and(|s| s.reopen.is_some()) {
            actions.push(action("split", "Open beside", "ctrl+enter", false));
        }
        if picker.chosen().is_some_and(|s| s.harness.is_some()) {
            actions.push(action("switch", &format!("Switch to {}", info.product), "tab", false));
        }
        actions.push(action("resume", "Resume", "enter", true));
    }
    let project = info.workspace.as_deref().and_then(|w| w.rsplit('/').find(|p| !p.is_empty()));
    let (state, empty) = match (&picker.error, picker.loading) {
        (Some(_), _) => (ui::PickerState::Error, String::new()),
        (None, true) => (ui::PickerState::Loading, String::new()),
        (None, false) if !picker.query.trim().is_empty() => {
            (ui::PickerState::Ready, format!("No sessions match “{}”", picker.query.trim()))
        }
        (None, false) if picker.all => {
            (ui::PickerState::Ready, "No sessions to reopen. Use --from to continue from saved history.".to_string())
        }
        (None, false) => (ui::PickerState::Ready, "No sessions yet in this project".to_string()),
    };
    let mut sheet = ui::picker()
        .key("sessions")
        .role("sand.sessions")
        .size(ui::PickerSize::Lg)
        .layout(ui::PickerLayout::Rows)
        .preview(ui::PickerPreview::None)
        .icon("history")
        .query(picker.query.clone())
        .cursor(picker.query.encode_utf16().count())
        .placeholder(if picker.all {
            "Search all sandboxes…".to_owned()
        } else {
            project.map_or("Search sessions…".to_string(), |p| format!("Search sessions in {p}…"))
        })
        .noun("sessions")
        .state(state)
        .empty(empty)
        .total(picker.sessions.len() as u64)
        .items(items.collect::<Vec<_>>())
        .order(order)
        .hits(hits)
        .current(picker.current.iter().cloned().collect::<Vec<_>>())
        .columns(columns)
        .actions(actions)
        .on_select(|item| Msg::HoverSession(item.to_string()))
        .on_activate(|item| Msg::Session(item.to_string()))
        .on_action("close", Msg::ClosePicker)
        .on_action("resume", Msg::ResumeChosen)
        .on_action("split", Msg::SplitChosen)
        .on_action("switch", Msg::SwitchChosen);
    if let Some(chosen) = picker.chosen() {
        sheet = sheet.selected(chosen.id.clone());
    }
    if let Some(error) = &picker.error {
        sheet = sheet.message(error.clone());
    }
    sheet.into()
}

fn spans(parts: &[(&str, &str)]) -> Vec<Span> {
    parts
        .iter()
        .map(|(text, style)| if style.is_empty() { Span::new(*text) } else { Span::new(*text).style(*style) })
        .collect()
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn duration(d: Duration) -> String {
    match d.as_millis() {
        ms if ms < 1000 => format!("{ms}ms"),
        ms if ms < 60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        ms => format!("{}m {}s", ms / 60_000, (ms / 1000) % 60),
    }
}

fn compact(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3).replace(".0k", "k"),
        n => n.to_string(),
    }
}

/// `18000` as `18,000`.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn cost(usd: f64) -> String {
    if usd < 0.005 { "<$0.01".to_string() } else { format!("${usd:.2}") }
}

/// One block of the transcript as omp lays it out: an assistant reply (its
/// text, thoughts, errors and the turn's usage), or a node of its own (a
/// tool, a group of reads, a message, a notice).
enum Block {
    Reply {
        key: String,
        children: Vec<Node<Msg>>,
        /// The turn was stopped here: Tern then leaves the work before it open.
        interrupted: bool,
    },
    Node(Node<Msg>),
}

/// Whether `entry` is a read that can join a group of reads: not one waiting for permission.
fn groupable_read<'a>(entry: &'a Entry, asking: Option<&ToolCall>) -> Option<&'a ToolCall> {
    match entry {
        Entry::Tool(tool)
            if tool.kind == "read"
                && !tool.content.iter().any(|c| matches!(c, ToolContent::Image(_)))
                && asking.is_none_or(|p| !std::ptr::eq(p, tool)) =>
        {
            Some(tool)
        }
        _ => None,
    }
}

/// The transcript as omp sends it to Tern: a flat run of blocks, where each
/// reply is a column of its own and tools sit between replies rather than in
/// them, so that Tern spaces and settles each block as its own.
fn transcript(t: &Transcript, info: &Info) -> Vec<Node<Msg>> {
    if let Some(agent) = t.viewed() {
        // Its keys are its own: folds, and Tern's nodes, go by them.
        return blocks(&agent.talk.entries, &format!("{}-", agent.id), agent.state.live(), t);
    }
    // Setup's log only with `--verbose`, or when it failed; otherwise the working line says how it goes.
    let log = !t.setup.steps.is_empty() && (info.verbose || (t.setup.failed() && t.failure.is_none()));
    // While nothing is said, the welcome card holds the header and is all the
    // transcript shows: what Tern needs to seat a floating composer in the
    // middle of the pane, until the first prompt or a resumed conversation.
    let empty = t.entries.is_empty() && t.turn != Turn::Exited;
    let mut nodes = Vec::new();
    if empty && !log {
        nodes.push(welcome(t, info, Some(header(t, info))));
    } else {
        nodes.push(header(t, info).into());
        if log {
            nodes.push(setup(&t.setup, info));
        }
        if empty && t.turn != Turn::Setup {
            nodes.push(welcome(t, info, None));
        }
    }
    nodes.extend(blocks(&t.entries, "", t.turn == Turn::Working, t));
    nodes
}

/// The blocks of a conversation, the main one or a subagent's, `live` while it
/// is written. Their keys start with `prefix`.
fn blocks(entries: &[Entry], prefix: &str, live: bool, t: &Transcript) -> Vec<Node<Msg>> {
    let pending = t.permission.as_ref().filter(|p| p.agent == t.viewing);
    // Switching harnesses keeps the old tool cards. Only the current
    // provider's indexed tool may ask, even if its id has been used before.
    let asking = pending.and_then(|p| t.permission_tool(p));
    let mut blocks: Vec<Block> = Vec::new();
    // A reply is being written: until a tool, a message or a notice comes between.
    let mut open = false;
    let last = entries.len().saturating_sub(1);
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        let key = format!("{prefix}e{i}");
        let streaming = i == last && live;
        match entry {
            Entry::User(text, images) => {
                open = false;
                blocks.push(Block::Node(user(key, text, images)));
            }
            Entry::Resumed(title) => {
                open = false;
                let label = if title.is_empty() { "Resumed".to_string() } else { format!("Resumed · {title}") };
                blocks.push(Block::Node(ui::rule().key(key).role("agent.resumed").label(label).into()));
            }
            Entry::Tool(tool) => {
                open = false;
                // Reads in a row share one line, as omp groups them.
                let reads: Vec<&ToolCall> = entries[i..].iter().map_while(|e| groupable_read(e, asking)).collect();
                if reads.len() > 1 {
                    blocks.push(Block::Node(read_group(key, &reads)));
                    i += reads.len();
                    continue;
                }
                let permission = pending.filter(|_| asking.is_some_and(|p| std::ptr::eq(p, tool)));
                blocks.push(Block::Node(tool_node(key, tool, permission, t)));
            }
            Entry::Notice(text) => {
                open = false;
                blocks.push(Block::Node(notice(key, text)));
            }
            Entry::Subagent(_) => {
                open = false;
                // Those launched in a row share a card.
                let ids = entries[i..].iter().map_while(|e| match e {
                    Entry::Subagent(id) => Some(id),
                    _ => None,
                });
                let launched: Vec<_> = ids.filter_map(|id| t.agent(id)).collect();
                i += launched.len().max(1);
                if !launched.is_empty() {
                    blocks.push(Block::Node(agents::task_card(key, &launched, t)));
                }
                continue;
            }
            Entry::AgentEnded { id, state, took } => {
                open = false;
                if let Some(agent) = t.agent(id) {
                    blocks.push(Block::Node(agents::ended(key, agent, *state, *took)));
                }
            }
            Entry::TurnEnd(usage) => {
                // The turn's usage closes its last reply, or stands alone after a tool.
                let footer = usage_footer(key, usage);
                let stopped = usage.stopped.is_some();
                match blocks.last_mut() {
                    Some(Block::Reply { children, interrupted, .. }) if open => {
                        children.push(footer);
                        *interrupted = stopped;
                    }
                    _ => blocks.push(Block::Reply {
                        key: format!("{prefix}r{i}"),
                        children: vec![footer],
                        interrupted: stopped,
                    }),
                }
                open = false;
            }
            Entry::Agent(_) | Entry::Image(_) | Entry::Thought(_) => {
                let child = match entry {
                    Entry::Agent(reply) => agent_reply(key, reply, streaming),
                    Entry::Image(image) => inline_image(image).key(key),
                    Entry::Thought(thought) => thought_node(key, thought, streaming, t),
                    _ => unreachable!("matched above"),
                };
                match blocks.last_mut() {
                    Some(Block::Reply { children, .. }) if open => children.push(child),
                    _ => blocks.push(Block::Reply {
                        key: format!("{prefix}r{i}"),
                        children: vec![child],
                        interrupted: false,
                    }),
                }
                open = true;
            }
        }
        i += 1;
    }
    let node = |block| match block {
        Block::Reply { key, children, interrupted } => {
            let mut reply = ui::col().key(key).role("omp.assistant").prop("chatPart", "reply");
            if interrupted {
                reply = reply.prop("interrupted", true);
            }
            reply.children(children).into()
        }
        Block::Node(node) => node,
    };
    blocks.into_iter().map(node).collect()
}

/// How long a thought took, as omp says it: whole seconds, at least one, under a minute.
fn thought_label(took: Duration) -> String {
    let ms = took.as_millis();
    if ms < 60_000 {
        format!("Thought for {}s", ((ms + 500) / 1000).max(1))
    } else {
        format!("Thought for {}", duration(took))
    }
}

/// A thought as omp's: open, with a spinner and its clock, while it streams;
/// folded to "Thought for 4s" once anything follows it.
fn thought_node(key: String, thought: &Thought, streaming: bool, t: &Transcript) -> Node<Msg> {
    let live = thought.took.is_none();
    let collapsed = t.folds.get(&key).copied().unwrap_or(!live);
    let section = ui::section()
        .key(key.clone())
        .role(if live { "omp.thinking.live" } else { "omp.thinking" })
        .prop("chatPart", "thought")
        .prop("live", live)
        .collapsible(true)
        .collapsed(collapsed)
        .on_toggle(move |collapsed| Msg::Toggle(key.clone(), collapsed));
    let section = match thought.took {
        None => section.head(
            ui::row()
                .key("head")
                .gap("sm")
                .align("center")
                .child(ui::spinner().style("starburst").role("omp.thinking.spin").key("spin"))
                .child(ui::text(spans(&[("Thinking…", "muted")])).key("label"))
                .child(ui::elapsed().since(thought.started).format("short").key("time")),
        ),
        Some(took) => section.head(spans(&[(&thought_label(took), "muted")])).prop("took", millis(took)),
    };
    section.child(ui::md(thought.text.clone()).key("body").prop("stream", live && streaming)).into()
}

/// Something sand says in the transcript (a cancelled turn), as omp's notice: an icon and its text.
fn notice(key: String, text: &str) -> Node<Msg> {
    ui::row()
        .key(key)
        .role("omp.notice.warning")
        .prop("chatPart", "notice")
        .tone("warning")
        .gap("sm")
        .align("start")
        .child(ui::icon("warning").key("icon"))
        .child(ui::text(text.to_string()).key("text").prop("wrap", "word").grow(1.0))
        .into()
}

/// Setup as a rail of steps while it runs; one folded summary line once the agent starts.
fn setup(setup: &Setup, info: &Info) -> Node<Msg> {
    let lines: Vec<TraceLine> = setup
        .steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let mut line = TraceLine::new(format!("s{i}"), step.title.clone());
            line.status = Some(
                match step.status {
                    StepStatus::Running => "running",
                    StepStatus::Done | StepStatus::Warned => "done",
                    StepStatus::Failed => "error",
                }
                .into(),
            );
            line.icon = match step.status {
                StepStatus::Warned => Some("warn".into()),
                _ => None,
            };
            let detail = step.waiting.as_ref().or(step.notes.last());
            line.detail = detail.map(|d| d.clone().into());
            match step.took {
                Some(took) => line.took = Some(millis(took)),
                None => line.age = Some(0),
            }
            line
        })
        .collect();
    // A step's notes and what a failed command printed open under it.
    let details = setup.steps.iter().enumerate().filter_map(|(i, step)| {
        let mut text = step.notes.join("\n");
        if let Some(output) = &step.output {
            text = format!("{text}\n{}", output.trim_end()).trim_start().to_string();
        }
        (step.notes.len() > 1 || step.output.is_some())
            .then(|| ui::text(text).prop("wrap", "word").key(format!("s{i}")))
    });
    let trace = ui::trace().key("setup").role("sand.setup").lines(lines).children(details);
    match setup.took {
        None => trace
            .variant("rail")
            .title(spans(&[("Setting up ", "muted"), (&info.sandbox, "accent")]))
            .status(if setup.failed() { "error" } else { "running" })
            .into(),
        Some(took) => {
            let summary = format!("Set up {} in {} · {} steps", info.sandbox, duration(took), setup.steps.len());
            trace
                .variant("summary")
                .summary(summary)
                .status(if setup.failed() { "error" } else { "done" })
                .took(millis(took))
                .into()
        }
    }
}

/// What heads the transcript all session, as omp's: the agent's logo and
/// name, its version and sand's, then where it runs.
fn header(t: &Transcript, info: &Info) -> ui::Col<Msg> {
    let mut version = Vec::new();
    if let Some((name, v)) = &info.agent {
        version.push(Span::new(format!("{name} v{v}")));
        version.push(Span::new("  ·  "));
    }
    version.push(Span::new(format!("sand v{}", env!("CARGO_PKG_VERSION"))));
    let mut where_ = vec![Span::new(info.model(t)).style("accent")];
    if let Some(effort) = info.effort(t) {
        where_.push(Span::new(format!(" · {effort}")).style("accent"));
    }
    where_.push(Span::new("  ·  ").style("muted"));
    where_.push(Span::new(format!("sandbox {}", info.sandbox)).style("strong"));
    if let Some(workspace) = &info.workspace {
        where_.push(Span::new(format!("  ·  {workspace}")).style("muted"));
    }
    ui::col()
        .key("header")
        .role("sand.header")
        .align("center")
        .gap("sm")
        .child(
            ui::row()
                .key("lockup")
                .role("sand.header.lockup")
                .align("center")
                .child(ui::icon(format!("app-{}", info.harness).as_str()).key("logo").role("sand.header.logo"))
                .child(
                    ui::col()
                        .key("name")
                        .child(ui::text(info.product.clone()).key("wordmark").role("sand.header.wordmark"))
                        .child(ui::text(version).key("version").role("sand.header.version")),
                ),
        )
        .child(ui::text(where_).key("where").role("agent.where"))
}

/// What greets the person before the first message, under the `header` (which
/// it holds unless the setup log comes between): the last session to continue,
/// the way to the others, and the keys.
fn welcome(t: &Transcript, info: &Info, header: Option<ui::Col<Msg>>) -> Node<Msg> {
    let tips: Vec<Span> = [("⇧Enter", "new line"), ("⇧Tab", "mode"), ("Esc", "stop"), ("Ctrl+C ×2", "quit")]
        .iter()
        .enumerate()
        .flat_map(|(i, (key, text))| {
            let gap = (i > 0).then(|| Span::new("   "));
            gap.into_iter().chain([Span::new(*key).style("key"), Span::new(format!(" {text}")).style("muted")])
        })
        .collect();
    let mut card = ui::card().key("welcome").role("omp.welcome").prop("chatPart", "welcome");
    if let Some(header) = header {
        card = card.child(header);
    }
    if let Some(last) = &t.last_session {
        card = card.child(starters(last, info));
    }
    card.child(ui::text(tips).key("tips").role("omp.welcome.tip")).into()
}

/// The last conversation to continue, led by its model's logo, and the picker
/// of the earlier ones.
fn starters(last: &SessionEntry, info: &Info) -> Node<Msg> {
    let label: String = last.label().chars().take(48).collect();
    ui::row()
        .key("starters")
        .role("agent.starters")
        .gap("sm")
        .wrap(true)
        .child(
            ui::button(format!("Continue “{label}”"))
                .key("continue")
                .variant("primary")
                .size("sm")
                .icon(session_icon(last, info).as_str())
                .on_click(Msg::ContinueLast),
        )
        .child(ui::button("All sessions").key("sessions").size("sm").icon("history").on_click(Msg::Sessions))
        .into()
}

/// The logo of the model a session last used, or else of its harness's maker.
fn session_icon(session: &SessionEntry, info: &Info) -> String {
    let harness = session.harness.as_deref().unwrap_or(&info.harness);
    let model = session.model.as_deref().unwrap_or_default();
    model_icon(harness, model, model)
}

/// A sent message, as omp's user card, with the images sent with it.
fn user(key: String, text: &str, images: &[Image]) -> Node<Msg> {
    let mut card = ui::card().key(key).role("omp.user").prop("chatPart", "prompt").tone("user");
    if !images.is_empty() {
        card = card.child(attachments("images", images, false));
    }
    if !text.is_empty() {
        card = card.child(ui::md(text.to_string()).key("text"));
    }
    card.into()
}

/// Images as attachment chips (their thumbnails once Tern has their blobs);
/// `removable` ones send `RemoveImage`. Chips, not tiles: Tern draws no
/// action icons on a tile, so it would have no Preview to click.
fn attachments(key: &str, images: &[Image], removable: bool) -> Node<Msg> {
    // Keyed by id, not place: Tern keeps a chip's state by key, and a
    // removed chip's must not pass to the next one or a new paste.
    let tiles = images.iter().map(|image| {
        let mut tile = ui::attachment(image.name.clone())
            .key(image.id)
            .variant("chip")
            .mime(image.mime.clone())
            .size(image.data.len() as u64)
            .removable(removable);
        if let Some((w, h)) = image.dims {
            tile = tile.meta(format!("{w}×{h}"));
        }
        if let Some(blob) = &image.blob {
            // Tern holds the image: it opens full size in the pane.
            tile =
                tile.blob(blob.clone()).actions(vec![IconAction::new("open").icon("eye").title("Preview")]).on_action(
                    "open",
                    Msg::PreviewImage(Preview { name: image.name.clone(), dims: image.dims, blob: blob.clone() }),
                );
        }
        if removable {
            tile = tile.on_action("remove", Msg::RemoveImage(image.id));
        }
        tile
    });
    ui::row().key(key).role("sand.attachments").gap("sm").wrap(true).children(tiles).into()
}

/// Keep diagnostics as literal, wrapping text, including paths and shell output.
pub(super) fn failure_card(failure: &super::model::Failure, fatal: bool) -> Node<Msg> {
    let mut body = ui::col()
        .key("body")
        .role("sand.failure.body")
        .gap("sm")
        .child(ui::text(failure.message.clone()).key("message").prop("wrap", "word"));
    if let Some(detail) = &failure.detail {
        body = body.child(ui::text(detail.clone()).key("detail").tone("muted").prop("wrap", "word"));
    }
    let card = ui::card()
        .key("failure")
        .role("agent.request")
        .tone("error")
        .icon("x-circle")
        .head(if fatal { "Sand could not continue" } else { "Sand could not complete the request" })
        .child(body);
    let button = if fatal {
        ui::button("Close").keys(["Enter"]).variant("primary")
    } else {
        ui::button("Dismiss").variant("quiet")
    };
    card.child(ui::row().key("actions").child(button.key("dismiss").size("sm").on_click(Msg::DismissFailure))).into()
}

/// The quiet line under a finished turn, as omp words it (`12.0s · 3.4k tok ·
/// $0.02 this turn`), the exact tokens on hover, and why it stopped early.
fn usage_footer(key: String, usage: &TurnUsage) -> Node<Msg> {
    let mut parts = vec![duration(usage.took)];
    parts.extend(usage.tokens.map(|n| format!("{} tok", compact(n))));
    parts.extend(usage.cost.filter(|usd| *usd > 0.0).map(cost));
    let mut exact = vec![duration(usage.took)];
    exact.extend(usage.tokens.map(|n| format!("{} tokens", thousands(n))));
    exact.extend(usage.cost.filter(|usd| *usd > 0.0).map(cost));
    let mut text = vec![Span::new(format!("{} this turn", parts.join(" · "))).style("muted")];
    if let Some(stopped) = &usage.stopped {
        text.push(Span::new(" · ").style("muted"));
        text.push(Span::new(stopped.clone()).style("warning"));
    }
    ui::row()
        .key(key)
        .role("omp.turn.usage")
        .gap("xs")
        .align("center")
        .title(format!("This turn: {}", exact.join(" · ")))
        .child(ui::text(text).key("t"))
        .into()
}

/// The `tool` icon names Tern knows, by ACP tool kind.
fn tool_name(kind: &str) -> &str {
    match kind {
        "execute" => "bash",
        "read" => "read",
        "edit" => "edit",
        "delete" | "move" => "write",
        "search" => "grep",
        "fetch" => "fetch",
        "think" => "think",
        other => other,
    }
}

fn verb(kind: &str) -> &'static str {
    match kind {
        "execute" => "Bash",
        "read" => "Read",
        "edit" => "Edit",
        "delete" => "Delete",
        "move" => "Move",
        "search" => "Search",
        "fetch" => "Fetch",
        "think" => "Think",
        _ => "Tool",
    }
}

/// A tool's name on its head: sand's host tools by their own name, the
/// rest by their kind.
fn tool_verb(tool: &ToolCall) -> &'static str {
    match tool.host {
        Some("host_run") => "Host run",
        Some("host_capture") => "Host capture",
        Some("host_stop") => "Host stop",
        Some("tern_ls") => "Tern ls",
        Some("tern_browser_open") => "Open preview",
        Some("tern_browser_snapshot") => "Read preview",
        Some("tern_browser_act") => "Interact with preview",
        Some("tern_browser_screenshot") => "Screenshot preview",
        Some("tern_browser_close") => "Close preview",
        Some("request_mount") => "Request mount",
        _ => verb(&tool.kind),
    }
}

/// A host tool's output without the sentence sand tells the agent first
/// (``Ran `make` in ~/app on the user's computer (id "run-1"), exited with
/// status 2.``, or host_capture's `[run-1: exited with status 0]`), and the
/// exit status that sentence gives. Any other reply, and one that is only
/// that sentence, stays whole.
fn host_output(text: &str) -> (Option<i64>, &str) {
    let text = text.trim_matches('\n');
    let (head, body) = text.split_once('\n').unwrap_or((text, ""));
    if !(head.starts_with("Ran `") || head.starts_with("Started `") || head.starts_with('[')) {
        return (None, text);
    }
    let exit = head
        .split_once("exited with status ")
        .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit() && c != '-').next()?.parse().ok());
    let body = body.trim_matches('\n');
    (exit, if body.is_empty() { text } else { body })
}

/// `+added −removed` over a tool's diffs, without a side that is zero, as omp
/// writes it; `None` without diffs.
fn diff_stat(content: &[ToolContent]) -> Option<String> {
    let (mut added, mut removed, mut any) = (0usize, 0usize, false);
    for item in content {
        if let ToolContent::Diff { old, new, .. } = item {
            any = true;
            let hunk = hunks(old.as_deref(), new);
            for line in hunk[0]["lines"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                match line.chars().next() {
                    Some('+') => added += 1,
                    Some('-') => removed += 1,
                    _ => {}
                }
            }
        }
    }
    if !any {
        return None;
    }
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!("+{added}"));
    }
    if removed > 0 {
        parts.push(format!("−{removed}"));
    }
    Some(if parts.is_empty() { "no changes".to_string() } else { parts.join(" ") })
}

/// The status Tern draws a tool with.
fn tool_status(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::Running => "running",
        ToolStatus::Done => "done",
        ToolStatus::Failed => "error",
        ToolStatus::Cancelled => "cancelled",
    }
}

/// Tools omp draws without a ring, as a line in the flow (a command, a read,
/// a search); the rest (edits and anything else) are cards.
fn inline_tool(kind: &str) -> bool {
    matches!(kind, "execute" | "read" | "search" | "fetch" | "think")
}

fn tool_node(key: String, tool: &ToolCall, permission: Option<&Permission>, t: &Transcript) -> Node<Msg> {
    let name = tool_name(&tool.kind);
    let execute = tool.kind == "execute";
    let mut node = ui::tool(name).key(key.clone()).role(format!("omp.tool.{name}"));
    // ACP titles often repeat the target, so the head reads verb and target,
    // and the agent's title is the tooltip.
    let host_reason = tool.host.filter(|_| !execute).and(tool.description.as_ref());
    node = match &tool.target {
        // A host tool reads `Host capture  why`, as a described command does.
        _ if let Some(reason) = host_reason => {
            node.title(tool_verb(tool)).target(reason.clone()).target_kind("text").intent(reason.clone())
        }
        Some((target, kind)) => {
            let kind = match kind {
                TargetKind::Command => "command",
                TargetKind::Path => "path",
                TargetKind::Pattern => "pattern",
                TargetKind::Query => "query",
            };
            if execute {
                // What the head's Copy command copies.
                node = node.prop("command", target.clone());
            }
            match tool.summary().filter(|_| execute) {
                // A described command reads `Bash  what it does`; the
                // command itself is the body's code.
                // Tern's folded work line reads the intent, else the command.
                Some(summary) => node
                    .title(tool_verb(tool))
                    .target(summary.to_string())
                    .target_kind("text")
                    .intent(summary.to_string()),
                None => {
                    let node = node.title(tool_verb(tool)).target(target.clone()).target_kind(kind);
                    // Tern heads with the intent: only when it says more than the target.
                    let title = tool.title.trim().trim_matches('`').trim();
                    if title.is_empty() || target.contains(title) { node } else { node.intent(tool.title.clone()) }
                }
            }
        }
        None if let Some(description) = &tool.description => {
            let title = if tool.title.is_empty() || tool.title == *description { tool_verb(tool) } else { &tool.title };
            node.title(title.to_string()).target(description.clone()).target_kind("text")
        }
        None if tool.title.is_empty() || tool.host.is_some() => node.title(tool_verb(tool)),
        None => node.title(tool.title.clone()),
    };
    // What the agent says another call does (an MCP tool's `reason`, a
    // subagent's `description`) is its line in a folded run and the head's tooltip.
    if !execute && let Some(description) = &tool.description {
        node = node.intent(description.clone());
    }
    let failed = tool.status == ToolStatus::Failed;
    // Tern addresses the action by node id. Never reuse that id for another
    // request, including a retry on this same tool.
    let status = if let Some(p) = permission
        && let Some((yes, no)) = p.notification_choices()
    {
        let serial = p.serial;
        node = node
            .key(format!("ask{serial}"))
            // Tern's card adds "Always" by default; lasting grants stay in the pane's list.
            .prop("ask", json!({"always": false}))
            .on_action("allow", Msg::AnswerTool { serial, index: yes })
            .on_action("deny", Msg::AnswerTool { serial, index: no });
        "ask"
    } else {
        tool_status(tool.status)
    };
    node = node.status(status).frame(if inline_tool(&tool.kind) || tool.host.is_some() { "inline" } else { "card" });
    // Tern counts on from the first `age` it gets (an unchanged one sends
    // nothing); a call that has not started yet has no clock.
    node = match tool.finished {
        None if tool.status == ToolStatus::Running => node.age(t.age(tool.started)),
        None => node,
        Some(end) => node.took(millis(end.saturating_duration_since(tool.started))),
    };
    if tool.status == ToolStatus::Cancelled {
        node = node.note("cancelled");
    }
    let stat = diff_stat(&tool.content);
    if let Some(stat) = &stat {
        node = node.meta(vec![stat.clone().into()]);
    }
    let blocks = if execute { bash_blocks(tool) } else { None };
    let has_body = !tool.content.is_empty() || (execute && (tool.status != ToolStatus::Pending || shows_command(tool)));
    if has_body {
        // As omp: everything starts folded to its preview but an edit, which
        // stays open while it is written; a failure stays open; what the person
        // folded or opened stays so.
        let default = if failed || tool.content.iter().any(|c| matches!(c, ToolContent::Image(_))) {
            false
        } else if stat.is_some() {
            tool.status.settled()
        } else {
            true
        };
        let collapsed = t.folds.get(&key).copied().unwrap_or(default);
        node = node.collapsible(true).collapsed(collapsed).on_toggle({
            let key = key.clone();
            move |collapsed| Msg::Toggle(key.clone(), collapsed)
        });
        node = match tool.kind.as_str() {
            // Limit the entire excerpt even when grep spans many files.
            "execute" if blocks.is_some() => node.preview(ToolPreview::Lines(16)),
            // The command and its output clamp themselves.
            "execute" => node.prop("preview", "children"),
            // A read's contents are the agent's business: the head says what it read.
            "read" => node.prop("preview", "none"),
            "search" => node.preview(ToolPreview::Lines(12)),
            // A host tool's output clamps itself, as a command's does.
            _ if tool.host.is_some() => node.prop("preview", "children"),
            _ => node.preview(ToolPreview::Lines(10)),
        };
        if stat.is_none() && !execute {
            node = node.tools(vec![ToolButton { id: "copy".into(), label: Some("Copy".into()), keys: Vec::new() }]);
        }
    }
    if let Some(approval) = tool.approval {
        node = node.approved(match approval {
            Approval::Once => "once",
            Approval::Always => "always",
            Approval::Denied => "denied",
        });
    }
    if execute {
        if has_body {
            node = node.child(run(tool, blocks));
        }
        return node.into();
    }
    for (i, content) in tool.content.iter().enumerate() {
        let child: Node<Msg> = match content {
            // A host tool's reply is output, drawn as a command's is.
            ToolContent::Text(text) if tool.host.is_some() => ui::ansi(host_output(&unfence(text)).1.to_string())
                .key(i)
                .role("omp.tool.bash.output")
                .preview(10)
                .into(),
            ToolContent::Text(text) if tool.kind == "search" => {
                for (part, block) in search_blocks(text).into_iter().enumerate() {
                    node = node.child(block.key(format!("{i}-{part}")));
                }
                continue;
            }
            ToolContent::Text(text) => ui::md(text.clone()).key(i).into(),
            ToolContent::Image(image) => inline_image(image).key(i),
            ToolContent::Diff { path, old, new } => {
                ui::diff().key(i).path(path.clone()).prop("hunks", hunks(old.as_deref(), new)).into()
            }
        };
        node = node.child(child);
    }
    node.into()
}

/// Grep labels hits with path:line: and surrounding context with path-line-.
fn grep_line(line: &str) -> Option<(&str, u64, bool, &str)> {
    // A name like lib-2-dev can also look like a context prefix.
    let mut context = None;
    for (i, sep) in line.match_indices([':', '-']) {
        let rest = &line[i + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if i > 0
            && digits > 0
            && rest[digits..].starts_with(sep)
            && let Ok(number @ 1..) = rest[..digits].parse()
        {
            let row = (&line[..i], number, sep == ":", &rest[digits + 1..]);
            if sep == ":" || std::path::Path::new(row.0).extension().is_some() {
                return Some(row);
            }
            context = Some(row);
        }
    }
    context
}

/// Only interpret a completed, single output. Live streams, diagnostics and
/// terminal styling stay in the ANSI view.
fn bash_blocks(tool: &ToolCall) -> Option<Vec<ui::Code<Msg>>> {
    if tool.status != ToolStatus::Done || tool.host.is_some() {
        return None;
    }
    let (command, TargetKind::Command) = tool.target.as_ref()? else { return None };
    let [ToolContent::Text(text)] = tool.content.as_slice() else { return None };
    if text.contains(['\x1b', '\0']) || tool.description.as_deref() == Some(text.trim()) {
        return None;
    }
    let script = super::model::shell_script(command);
    let words = super::describe::single_command(script.as_deref().unwrap_or(command))?;
    let (program, args) = words.split_first()?;
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let text = if tool.streamed { text.strip_suffix('\n').unwrap_or(text) } else { code_body(text) };
    if text.is_empty() {
        return None;
    }
    let (path, start) = match program.rsplit('/').next()? {
        "grep" | "rg" => {
            return Some(match grep_file(&args) {
                Some((path, false)) => vec![ui::code(text).path(path)],
                Some((path, true)) => grep_blocks(text, Some(path)),
                None => grep_blocks(text, None),
            });
        }
        "tail" => match args.as_slice() {
            [file] => (*file, None),
            ["-n" | "--lines", count, file] => (*file, tail_start(count)?),
            [flag, file] => {
                let count = flag
                    .strip_prefix("-n")
                    .or_else(|| flag.strip_prefix("--lines="))
                    .or_else(|| flag.strip_prefix('-'))?;
                (*file, tail_start(count)?)
            }
            _ => return None,
        },
        "sed" => {
            let ["-n", range, file] = args.as_slice() else { return None };
            let range = range.strip_suffix('p')?;
            let first = match range.split_once(',') {
                Some((first, last)) if last == "$" || last.parse::<u64>().is_ok() => first,
                None => range,
                _ => return None,
            };
            (*file, Some(first.parse::<i64>().ok().filter(|n| *n > 0)?))
        }
        _ => return None,
    };
    if path.starts_with('-') || path.contains(['*', '?', '[', '$', '`']) {
        return None;
    }
    let mut code = ui::code(text).path(path);
    if let Some(start) = start {
        code = code.numbers(true).start(start);
    }
    Some(vec![code])
}

fn tail_start(count: &str) -> Option<Option<i64>> {
    let n = count.parse::<i64>().ok()?;
    Some((count.starts_with('+') && n > 0).then_some(n))
}

/// With one input file grep usually omits the path. Only infer it when
/// the arguments distinguish a file from a pattern or an option value.
fn grep_file<'a>(args: &[&'a str]) -> Option<(&'a str, bool)> {
    let mut numbered = false;
    let mut args = args.iter().copied().peekable();
    while let Some(flag) = args.next_if(|arg| arg.starts_with('-')) {
        match flag {
            "--" => break,
            "-A" | "-B" | "-C" | "-m" | "--context" | "--after-context" | "--before-context" => {
                args.next()?.parse::<u64>().ok()?;
            }
            "--line-number" => numbered = true,
            "--ignore-case" | "--fixed-strings" => {}
            _ if flag[1..].chars().all(|c| "niwEFvsh".contains(c)) => numbered |= flag.contains('n'),
            _ if ["-A", "-B", "-C"].iter().any(|prefix| flag.starts_with(prefix)) => {
                flag[2..].parse::<u64>().ok()?;
            }
            _ => return None,
        }
    }
    let _pattern = args.next()?;
    let path = args.next()?;
    (args.next().is_none() && !path.starts_with('-') && !path.contains(['*', '?', '[', '$', '`']))
        .then_some((path, numbered))
}

fn code_body(text: &str) -> &str {
    let body = text
        .strip_prefix("```")
        .and_then(|s| s.split_once('\n'))
        .and_then(|(_, body)| body.trim_end().strip_suffix("```"))
        .unwrap_or(text);
    body.strip_suffix('\n').unwrap_or(body)
}

fn search_blocks(text: &str) -> Vec<ui::Code<Msg>> {
    grep_blocks(code_body(text), None)
}

/// Give Tern the original source and gutter for each file. Keep summaries,
/// file lists and other formats literal, including Markdown punctuation.
fn grep_blocks<'a>(text: &'a str, file: Option<&'a str>) -> Vec<ui::Code<Msg>> {
    let parse = |line: &'a str| {
        if let Some(path) = file {
            let end = line.bytes().take_while(u8::is_ascii_digit).count();
            if end > 0 && line[end..].starts_with([':', '-']) {
                return Some((path, line[..end].parse().ok()?, line[end..].starts_with(':'), &line[end + 1..]));
            }
        }
        grep_line(line)
    };
    if let Some(path) = file
        && !text.lines().any(|line| parse(line).is_some())
    {
        return vec![ui::code(text).path(path)];
    }
    let mut blocks = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.peek() {
        let Some((path, ..)) = parse(line) else {
            let mut plain = Vec::new();
            while let Some(next) = lines.next_if(|next| parse(next).is_none()) {
                plain.push(next);
            }
            blocks.push(ui::code(plain.join("\n")).lang("text"));
            continue;
        };
        let mut nums = Vec::new();
        let mut code = Vec::new();
        let mut marks = Vec::new();
        while let Some(next) = lines.peek() {
            if *next == "--" {
                lines.next();
                continue;
            }
            let Some((file, n, matched, body)) = parse(next) else { break };
            if file != path || nums.last().is_some_and(|last| n <= *last) {
                break;
            }
            nums.push(n);
            code.push(body);
            if matched {
                marks.push(CodeMark { line: n, tone: Some(Tone::Accent), ..Default::default() });
            }
            lines.next();
        }
        blocks.push(ui::code(code.join("\n")).path(path).numbers(true).nums(nums).marks(marks));
    }
    blocks
}

/// A command's output without the Markdown fence agents wrap it in
/// (Claude Code's ```` ```console ````), language and all.
fn unfence(text: &str) -> String {
    let text = text.trim();
    let Some(rest) = text.strip_prefix("```") else { return text.to_string() };
    // The fence's language runs to the end of its line.
    let body = match rest.split_once('\n') {
        Some((lang, body)) if !lang.contains(char::is_whitespace) => body,
        Some(_) => rest,
        None => rest.trim_start_matches(|c: char| !c.is_whitespace()),
    };
    body.trim_end().strip_suffix("```").unwrap_or(body).trim_matches('\n').trim_end().to_string()
}

/// How much of a running command's output is drawn: each addition sends the
/// text anew. All of it is there once the command ends.
const LIVE_OUTPUT: usize = 64 * 1024;

/// A command's output to draw. A terminal's is raw: its indentation and any
/// fence in it are the command's own.
fn command_text(tool: &ToolCall, text: &str) -> String {
    if !tool.streamed {
        return unfence(text);
    }
    let text = text.trim_start_matches('\n').trim_end();
    if tool.status.settled() { text.to_string() } else { last_lines(text, LIVE_OUTPUT).to_string() }
}

/// The whole lines in the last `max` bytes of `text`, or those bytes if they
/// are all one line.
fn last_lines(text: &str, max: usize) -> &str {
    let Some(over) = text.len().checked_sub(max).filter(|over| *over > 0) else { return text };
    let from = (over..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len());
    let tail = &text[from..];
    tail.split_once('\n').map_or(tail, |(_, lines)| lines)
}

/// Whether a command's body draws the command: when the head has a
/// description in its place, or the command takes more than a line.
fn shows_command(tool: &ToolCall) -> bool {
    tool.target.as_ref().is_some_and(|(command, kind)| {
        *kind == TargetKind::Command && (tool.summary().is_some() || command.contains('\n'))
    })
}

/// A command's body as omp's run: the command (see `shows_command`), its
/// output following the tail, and a foot with how it ended and its clock.
fn run(tool: &ToolCall, blocks: Option<Vec<ui::Code<Msg>>>) -> Node<Msg> {
    let tone = match tool.status {
        ToolStatus::Failed => Some("error"),
        ToolStatus::Cancelled => Some("warning"),
        _ => None,
    };
    let mut col = ui::col().key("run").role("omp.run").gap("none");
    if let Some(tone) = tone {
        col = col.tone(tone);
    }
    if let Some((command, _)) = tool.target.as_ref().filter(|_| shows_command(tool)) {
        col = col.child(
            ui::code(command.clone())
                .key("command")
                .role("omp.tool.bash.command")
                .lang("bash")
                .prop("preview", json!({"lines": 6})),
        );
    }
    let mut exit = None;
    if let Some(blocks) = blocks {
        for (i, block) in blocks.into_iter().enumerate() {
            col = col.child(block.key(i).role("omp.tool.bash.output"));
        }
    } else {
        for (i, content) in tool.content.iter().enumerate() {
            let child: Node<Msg> = match content {
                // Claude Code sends the description as the content until output comes.
                ToolContent::Text(text) if !tool.streamed && tool.description.as_deref() == Some(text.trim()) => {
                    continue;
                }
                // A command run on the host: its output, without what sand tells the agent.
                ToolContent::Text(text) if tool.host.is_some() => {
                    let text = unfence(text);
                    let (status, output) = host_output(&text);
                    exit = exit.or(status);
                    ui::ansi(output.to_string())
                        .key(i)
                        .role("omp.tool.bash.output")
                        .follow(!tool.status.settled())
                        .preview(10)
                        .into()
                }
                ToolContent::Text(text) => ui::ansi(command_text(tool, text))
                    .key(i)
                    .role("omp.tool.bash.output")
                    .follow(!tool.status.settled())
                    .preview(10)
                    .into(),
                ToolContent::Image(image) => inline_image(image).key(i),
                ToolContent::Diff { path, old, new } => {
                    ui::diff().key(i).path(path.clone()).prop("hunks", hunks(old.as_deref(), new)).into()
                }
            };
            col = col.child(child);
        }
    }
    let (state, tone) = match (tool.status, exit) {
        (ToolStatus::Pending | ToolStatus::Running, _) => ("Running".to_string(), "pending"),
        // The host's command failed, though the tool that ran it did not.
        (ToolStatus::Done, Some(code)) if code != 0 => (format!("Exit {code}"), "error"),
        (ToolStatus::Done, _) => ("Done".to_string(), "success"),
        (ToolStatus::Failed, _) => ("Failed".to_string(), "error"),
        (ToolStatus::Cancelled, _) => ("Cancelled".to_string(), "muted"),
    };
    let clock = match tool.finished {
        None => ui::elapsed().age(0i64),
        Some(end) => {
            let took = millis(end.saturating_duration_since(tool.started));
            ui::elapsed().age(i64::try_from(took).unwrap_or(i64::MAX)).stopped(took)
        }
    };
    let foot = ui::row()
        .key("foot")
        .role("omp.run.foot")
        .gap("sm")
        .align("center")
        .child(ui::text(state).key("state").role("omp.run.state").tone(tone))
        .child(clock.key("time").role("omp.run.time").format("short"));
    col.child(foot).into()
}

/// Reads in a row, as omp groups them: one inline line, `Read 3 files`, with
/// a row per file, the directory faint and the name strong.
fn read_group(key: String, reads: &[&ToolCall]) -> Node<Msg> {
    let status = if reads.iter().any(|r| r.status == ToolStatus::Failed) {
        ToolStatus::Failed
    } else if reads.iter().any(|r| !r.status.settled()) {
        ToolStatus::Running
    } else if reads.iter().all(|r| r.status == ToolStatus::Cancelled) {
        ToolStatus::Cancelled
    } else {
        ToolStatus::Done
    };
    let mut node = ui::tool("read")
        .key(key)
        .role("omp.tool.read")
        .title("Read")
        .target(format!("{} files", reads.len()))
        .target_kind("text")
        .status(tool_status(status))
        .frame("inline");
    if status == ToolStatus::Failed {
        node = node.tone("error");
    }
    let started = reads.iter().map(|r| r.started).min();
    let finished = reads.iter().map(|r| r.finished).collect::<Option<Vec<_>>>().and_then(|f| f.into_iter().max());
    node = match (started, finished) {
        (Some(start), Some(end)) if status.settled() => node.took(millis(end.saturating_duration_since(start))),
        _ if status == ToolStatus::Running => node.age(0i64),
        _ => node,
    };
    for (i, read) in reads.iter().enumerate() {
        let path = read.target.as_ref().map_or(read.title.as_str(), |(target, _)| target.as_str());
        let (dir, base) = match path.rsplit_once('/') {
            Some((dir, base)) => (format!("{dir}/"), base),
            None => (String::new(), path),
        };
        let (icon, tone) = match read.status {
            ToolStatus::Failed => ("x-circle", Some("error")),
            ToolStatus::Pending | ToolStatus::Running => ("file", Some("pending")),
            _ => ("file", None),
        };
        let mut row =
            ui::row().key(i).role("omp.tool.file").gap("sm").align("center").child(ui::icon(icon).key("icon")).child(
                ui::text(spans(&[(&dir, "dim"), (base, "strong")]))
                    .key("path")
                    .prop("lines", 1)
                    .prop("truncate", "middle"),
            );
        if let Some(tone) = tone {
            row = row.tone(tone);
        }
        node = node.child(row);
    }
    node.into()
}

/// One hunk around the lines that changed between `old` and `new`, with a
/// few lines of context; a new file is all additions.
fn hunks(old: Option<&str>, new: &str) -> Value {
    let new_lines: Vec<&str> = new.lines().collect();
    let Some(old) = old else {
        let lines: Vec<String> = new_lines.iter().map(|l| format!("+{l}")).collect();
        return json!([{"oldStart": 0, "newStart": 1, "lines": lines}]);
    };
    let old_lines: Vec<&str> = old.lines().collect();
    let prefix = old_lines.iter().zip(&new_lines).take_while(|(a, b)| a == b).count();
    let max_suffix = old_lines.len().min(new_lines.len()) - prefix;
    let suffix =
        old_lines.iter().rev().zip(new_lines.iter().rev()).take(max_suffix).take_while(|(a, b)| a == b).count();
    let start = prefix.saturating_sub(CONTEXT);
    let mut lines: Vec<String> = old_lines[start..prefix].iter().map(|l| format!(" {l}")).collect();
    lines.extend(old_lines[prefix..old_lines.len() - suffix].iter().map(|l| format!("-{l}")));
    lines.extend(new_lines[prefix..new_lines.len() - suffix].iter().map(|l| format!("+{l}")));
    let tail = new_lines.len() - suffix;
    lines.extend(new_lines[tail..(tail + CONTEXT).min(new_lines.len())].iter().map(|l| format!(" {l}")));
    json!([{"oldStart": start + 1, "newStart": start + 1, "lines": lines}])
}

fn dock(t: &Transcript, composer: &Composer, info: &Info) -> Vec<Node<Msg>> {
    let mut nodes = Vec::new();
    if let Some(question) = &t.question {
        nodes.push(question_card(t, question));
    }
    for (i, ask) in t.confirms.iter().enumerate() {
        nodes.push(confirm_card(i, ask));
    }
    for approval in &t.network {
        nodes.push(network_card(approval, info));
    }
    // A host sbx holds an approval for is answered there.
    for blocked in t.blocked.iter().filter(|b| !t.network.iter().any(|a| a.host == b.host)) {
        nodes.push(blocked_card(blocked, info));
    }
    if let Some(failure) = &t.failure {
        nodes.push(failure_card(failure, t.turn == Turn::Exited));
    }
    if !t.notes.is_empty() {
        nodes.push(notes(t));
    }
    if let Some(alert) = composer.alert() {
        nodes.push(composer_alert(alert));
    }
    // As omp's dock: the activity (the plan, the working line), then what
    // waits its turn right over the composer.
    if !t.plan.is_empty() {
        nodes.push(plan(t));
    }
    let working = working(t, info);
    match agents::tray(t, info) {
        // Tern reads the status row right before its tray, empty too.
        Some(tray) => {
            let status = ui::col().key("hud").role("omp.hud.status").children(working);
            let activity = ui::row().key("activity").role("omp.hud.activity").align("center").child(status);
            nodes.extend([activity.into(), tray]);
        }
        None => nodes.extend(working),
    }
    if let Some((from_end, _)) = &t.queue_edit {
        let number = t.queue.len().saturating_sub(*from_end) + 1;
        nodes.push(
            ui::row()
                .key(format!("editing{}", t.queue_revision))
                .role("sand.queue.editing")
                .gap("sm")
                .align("center")
                .child(ui::text(format!("Editing follow-up {number}")).key("label").grow(1.0))
                .child(
                    ui::button("Cancel")
                        .key("cancel")
                        .variant("quiet")
                        .size("sm")
                        .title("Restore the original message (Esc)")
                        .on_click(Msg::Queue(t.queue_revision, QueueAction::Cancel)),
                )
                .child(
                    ui::button("Save")
                        .key("save")
                        .variant("primary")
                        .size("sm")
                        .title("Update the queued message (Enter)")
                        .on_click(Msg::Queue(t.queue_revision, QueueAction::Save)),
                )
                .into(),
        );
    } else if !t.queue.is_empty() {
        nodes.push(queue(t));
    }
    nodes.push(composer_node(t, composer, info));
    nodes
}

/// The context in use, as omp's composer shows it: a meter along the card's
/// top edge with the share used and the window's size, amber from half the
/// window or 150k tokens and red from 90% or 500k, a mark where it compacts.
/// Hovering says it in words and a click opens [`context_panel`].
fn context_bar(t: &Transcript) -> Option<Node<Msg>> {
    let (used, size) = t.context_use()?;
    let of = |tokens: u64| (tokens as f64 / size as f64).min(1.0);
    let mut title = vec![
        format!("Context {:.0}% used", of(used) * 100.0),
        format!("{} of {} tokens", compact(used), compact(size)),
    ];
    let mut meter = ui::meter()
        .key("context")
        .role("omp.composer.context")
        .value(of(used))
        .thresholds(ui::Thresholds { warn: Some(of(150_000).min(0.5)), bad: Some(of(500_000).min(0.9)) })
        .label(format!("{:.0}%", of(used) * 100.0))
        .total(compact(size));
    if let Some(at) = t.breakdown.as_ref().and_then(|b| b.threshold(size)) {
        let compacts = format!("Auto-compact at {:.0}%", of(at) * 100.0);
        title.push(compacts.clone());
        meter = meter.marks([ui::MeterMark {
            at: of(at),
            title: Some(compacts),
            icon: Some("context.compaction".into()),
            tone: None,
        }]);
    }
    Some(meter.title(title.join("\n")).on_click(Msg::ShowContext).into())
}

/// The color of a kind of content in the context's window.
fn context_token(id: &str) -> &'static str {
    match id {
        "system_prompt" => "accent",
        "system_tools" => "warning",
        "mcp_tools" | "mcp_instructions" => "error",
        "memory_files" => "muted",
        "custom_agents" => "info",
        "skills" => "success",
        _ => "userMessageText",
    }
}

/// What fills the context, as omp's `/context`: the total, a bar of the kinds
/// of content up to the room kept for compacting, and a row for each.
fn context_panel(t: &Transcript, info: &Info) -> Node<Msg> {
    let share = |tokens: u64, size: u64| match tokens as f64 / size as f64 * 100.0 {
        p if p > 0.0 && p < 0.05 => "<0.1%".to_string(),
        p => format!("{p:.1}%"),
    };
    let row = |key: String, glyph: &str, token: &str, name: &str, tokens: u64, size: u64| {
        ui::row()
            .key(key)
            .role("sand.context.row")
            .child(ui::text(spans(&[(glyph, token)])).key("glyph"))
            .child(ui::text(name.to_string()).key("name").role("sand.context.name").grow(1.0))
            .child(ui::text(compact(tokens)).key("tokens").role("sand.context.tokens"))
            .child(ui::text(share(tokens, size)).key("share").role("sand.context.share"))
    };
    let mut body = ui::col().key("body").role("omp.context");
    if let Some((used, size)) = t.context_use() {
        let of = |tokens: u64| (tokens as f64 / size as f64).min(1.0);
        let breakdown = t.breakdown.as_ref();
        let threshold = breakdown.and_then(|b| b.threshold(size));
        let room = match threshold {
            Some(at) if used >= at => format!("Past auto-compaction at {:.0}%", of(at) * 100.0),
            Some(at) => format!("{} left before auto-compaction at {:.0}%", compact(at - used), of(at) * 100.0),
            None => format!("{} free", compact(size.saturating_sub(used))),
        };
        let mut kinds: Vec<(String, &str, &str, u64)> = breakdown
            .map(|b| b.split(used))
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, (c, tokens))| (format!("c{i}"), context_token(&c.id), c.name.as_str(), tokens))
            .collect();
        if kinds.is_empty() {
            kinds.push(("used".into(), "accent", "Used", used));
        }
        let buffer = threshold.map_or(0, |at| size - at.max(used).min(size));
        let free = size.saturating_sub(used + buffer);
        let part = |tokens: u64, token: &str, name: &str, hatch: bool| ui::Part {
            value: of(tokens),
            token: Some(token.to_string()),
            label: Some(format!("{name} · {} tokens ({})", compact(tokens), share(tokens, size))),
            hatch: hatch.then_some(true),
        };
        let mut parts: Vec<ui::Part> =
            kinds.iter().map(|(_, token, name, tokens)| part(*tokens, token, name, false)).collect();
        parts.push(part(free, "track", "Free space", false));
        let mut rows: Vec<Node<Msg>> = kinds
            .iter()
            .map(|(key, token, name, tokens)| row(key.clone(), "■", token, name, *tokens, size).into())
            .collect();
        if buffer > 0 {
            parts.push(part(buffer, "warning", "Auto-compact buffer", true));
            rows.push(row("buffer".into(), "▨", "warning", "Auto-compact buffer", buffer, size).into());
        }
        rows.push(row("free".into(), "□", "dim", "Free space", free, size).into());
        let mut meter =
            ui::meter().key("bar").value(of(used)).style(ui::MeterStyle::Bar).size(ui::Size::Lg).parts(parts);
        if let Some(at) = threshold {
            meter = meter.marks([ui::MeterMark {
                at: of(at),
                tone: Some(Tone::Warning),
                title: Some(format!("Auto-compaction at {:.0}% · {} tokens", of(at) * 100.0, compact(at))),
                icon: None,
            }]);
        }
        let detail = format!(" of {} tokens · {:.0}%", compact(size), of(used) * 100.0);
        body = body
            .child(
                ui::row()
                    .key("summary")
                    .role("omp.context.summary")
                    .align("baseline")
                    .wrap(true)
                    .child(
                        ui::text(spans(&[(&compact(used), "strong"), (&detail, "dim")]))
                            .key("used")
                            .role("omp.context.used")
                            .grow(1.0),
                    )
                    .child(ui::text(room).key("room").role("omp.context.room")),
            )
            .child(meter)
            .child(ui::col().key("rows").role("sand.context.rows").children(rows));
    }
    let note = match t.breakdown_read {
        _ if t.context_use().is_none() && t.breakdown_read != Reading::Pending => {
            format!("{} has not reported its context yet.", info.product)
        }
        Reading::Unsupported if t.breakdown.is_none() => {
            format!("{} does not say what fills its context.", info.product)
        }
        Reading::Pending if t.breakdown.is_none() => "Reading what fills it…".to_string(),
        Reading::Failed if t.breakdown.is_none() => "What fills it could not be read.".to_string(),
        Reading::Failed => "These shares are from an earlier read; a new one failed.".to_string(),
        _ => "The split is an estimate. MCP tools count as messages.".to_string(),
    };
    body = body.child(ui::text(note).key("note").role("sand.context.note").prop("wrap", "word"));
    let model = format!(" · {}", info.model(t));
    let head = spans(&[("Context", "strong"), (&model, "muted")]);
    ui::overlay()
        .key("context")
        .role("omp.overlay.context")
        .anchor(ui::Anchor::Center)
        .size("md")
        .modal(true)
        .head(head)
        .end(ui::button("Close").key("close").variant("quiet").size("sm").keys(["esc"]).on_click(Msg::CloseContext))
        .child(body)
        .into()
}

/// What happened while the pane was hidden, until the next message or a dismissal.
fn notes(t: &Transcript) -> Node<Msg> {
    let rows = t.notes.iter().enumerate().map(|(i, note)| {
        let icon = match note.tone {
            "success" => "check",
            "error" => "x-circle",
            _ => "bell",
        };
        ui::row()
            .key(i)
            .gap("xs")
            .align("center")
            .child(ui::icon(icon).tone(note.tone).key("i"))
            .child(ui::text(note.text.clone()).key("t"))
    });
    ui::row()
        .key("notes")
        .role("sand.notes")
        .align("center")
        .gap("md")
        .child(ui::col().key("list").gap("xs").grow(1.0).children(rows))
        .child(ui::button("Dismiss").key("dismiss").variant("quiet").size("sm").on_click(Msg::DismissNotes))
        .into()
}

/// The follow-ups waiting for the agent, each with its ✕; paused, a choice.
fn queue(t: &Transcript) -> Node<Msg> {
    let total = t.queue.len();
    let mut col = ui::col().key("queue").role("sand.queue").prop("chatPart", "queue").gap("xs");
    for (i, prompt) in t.queue.iter().enumerate() {
        let mut line: String = prompt.text.lines().next().unwrap_or_default().chars().take(120).collect();
        if !prompt.images.is_empty() {
            let n = prompt.images.len();
            line.push_str(&format!(
                "{}{n} image{}",
                if line.is_empty() { "" } else { " · " },
                if n == 1 { "" } else { "s" }
            ));
        }
        // As omp's queue: an arrow into the composer, the line cut to fit, and
        // on the first row how many wait.
        let mut row = ui::row()
            .key(format!("q{}-{i}", t.queue_revision))
            .role("omp.queue.item")
            .gap("sm")
            .align("center")
            .child(ui::icon("corner-down-right").tone("muted").key("i"))
            .child(ui::text(line).key("t").prop("wrap", "none").prop("truncate", "end").grow(1.0));
        if i == 0 && total > 1 {
            row = row.child(ui::badge(format!("{total} queued")).key("n").role("omp.queue.count"));
        }
        let move_button = |label: &str, title: &str, step: isize| {
            ui::button(label.to_owned())
                .key(format!("move{step}"))
                .variant("quiet")
                .size("sm")
                .title(title.to_owned())
                .on_click(Msg::Queue(t.queue_revision, QueueAction::Move(i, step)))
        };
        if i > 0 {
            row = row.child(move_button("↑", "Move earlier", -1));
        }
        if i + 1 < total {
            row = row.child(move_button("↓", "Move later", 1));
        }
        row = row.child(
            ui::button("")
                .key("edit")
                .icon("pencil")
                .title("Edit follow-up")
                .variant("quiet")
                .size("sm")
                .on_click(Msg::Queue(t.queue_revision, QueueAction::Edit(i))),
        );
        col = col.child(
            row.child(
                ui::button("Send now")
                    .key("force")
                    .variant("quiet")
                    .size("sm")
                    .icon("send")
                    .title("Stop the current turn and send this now (Ctrl+Enter sends the draft now)")
                    .on_click(Msg::Queue(t.queue_revision, QueueAction::Force(i))),
            )
            .child(
                ui::button("✕")
                    .key("drop")
                    .variant("quiet")
                    .size("sm")
                    .title("Take back")
                    .on_click(Msg::Queue(t.queue_revision, QueueAction::Remove(i))),
            ),
        );
    }
    if t.queue_paused {
        col = col.child(
            ui::row()
                .key(format!("paused{}", t.queue_revision))
                .role("sand.queue.paused")
                .gap("sm")
                .align("center")
                .child(ui::text(spans(&[("Queue paused after the turn stopped", "warning")])).key("t").grow(1.0))
                .child(
                    ui::button("Continue queue")
                        .key("go")
                        .variant("primary")
                        .size("sm")
                        .on_click(Msg::Queue(t.queue_revision, QueueAction::Continue)),
                )
                .child(
                    ui::button("Discard")
                        .key("drop")
                        .variant("quiet")
                        .size("sm")
                        .on_click(Msg::Queue(t.queue_revision, QueueAction::Discard)),
                ),
        );
    }
    col.into()
}

/// A question only the person may answer: sand asks it here instead of in a
/// host dialog, where the agent cannot click either.
fn confirm_card(index: usize, ask: &super::Confirm) -> Node<Msg> {
    let mut paragraphs = ask.question.split("\n\n");
    let head = paragraphs.next().unwrap_or_default().to_string();
    let (icon, tone) = if head.contains("image") {
        ("download", "info")
    } else if head.contains("mount") {
        ("folder-plus", "warning")
    } else if head.contains("run a command") {
        ("play", "warning")
    } else if head.contains("pane") {
        ("terminal", "warning")
    } else {
        ("globe", "warning")
    };
    let mut card = ui::card().key(format!("confirm{index}")).role("agent.request").tone(tone).icon(icon).head(head);
    // Plain text, not Markdown: a command's `$`, `*` and `|` would turn into
    // math, emphasis and tables. The command itself shows as code.
    for (i, paragraph) in paragraphs.enumerate() {
        let key = format!("p{i}");
        card = card.child(if let Some(command) = paragraph.strip_prefix("$ ") {
            ui::code(command.to_string()).key(key).lang("bash").into()
        } else if let Some(said) = paragraph.strip_prefix("The agent says: ") {
            let node: Node<Msg> =
                ui::text(spans(&[("The agent says ", "muted"), (said, "em")])).key(key).prop("wrap", "word").into();
            node
        } else {
            ui::text(paragraph.to_string()).key(key).prop("wrap", "word").into()
        });
    }
    let mut answers = ui::row().key("answers").gap("sm").child(
        ui::button(ask.yes.clone())
            .key("allow")
            .variant("primary")
            .size("sm")
            .on_click(Msg::Confirm(index, super::ConfirmAnswer::Allow)),
    );
    if let Some(all) = &ask.all {
        answers = answers.child(
            ui::button(all.clone())
                .key("all")
                .size("sm")
                .title("Allow this, and approve the next host actions without asking (toggle it beside the mode, under the input)")
                .on_click(Msg::Confirm(index, super::ConfirmAnswer::AllowAll)),
        );
    }
    if let Some(all_pane) = &ask.all_pane {
        answers = answers.child(
            ui::button(all_pane.clone())
                .key("all-pane")
                .size("sm")
                .title("Run this in a pane, and open the next commands in panes without asking (toggle it beside the mode, under the input)")
                .on_click(Msg::Confirm(index, super::ConfirmAnswer::AllowAllInPane)),
        );
    }
    if let Some(alt) = &ask.alt {
        answers = answers.child(
            ui::button(alt.clone())
                .key("pane")
                .size("sm")
                .on_click(Msg::Confirm(index, super::ConfirmAnswer::AllowInPane)),
        );
    }
    answers = answers.child(
        ui::button(ask.no.clone()).key("deny").size("sm").on_click(Msg::Confirm(index, super::ConfirmAnswer::Deny)),
    );
    card.child(answers).into()
}

/// The answers sbx offers to an approval, the first that allows it leading.
fn network_answers(approval: &crate::network::Approval) -> ui::Row<Msg> {
    let mut answers = ui::row().key("answers").gap("sm").wrap(true);
    let mut first_allow = true;
    for (i, choice) in approval.options.iter().enumerate() {
        let mut button = ui::button(choice.label.clone()).key(i).size("sm");
        if crate::network::is_deny(choice) {
            button = button.variant("quiet");
        } else if first_allow {
            button = button.variant("primary");
            first_allow = false;
        }
        answers = answers.child(button.on_click(Msg::Network(approval.id.clone(), choice.id.clone())));
    }
    answers
}

/// Network access sbx blocked and holds for the person, with its own options.
fn network_card(approval: &crate::network::Approval, info: &Info) -> Node<Msg> {
    ui::card()
        .key(format!("net-{}", approval.id))
        .role("agent.request")
        .tone("warning")
        .icon("globe")
        .head(format!("Network access to {}", approval.host))
        .child(
            ui::text(spans(&[(
                &format!("The sandbox {} was blocked from reaching this host. sbx asks what to do.", info.sandbox),
                "muted",
            )]))
            .key("why"),
        )
        .child(network_answers(approval))
        .into()
}

/// A host a tool's output says the policy blocked, which sbx holds no
/// approval for: allowing adds a rule for this sandbox alone.
fn blocked_card(blocked: &Blocked, info: &Info) -> Node<Msg> {
    let (why, allow) = if blocked.ruled {
        ("A deny rule blocks this host for", "Lift the deny rule and allow")
    } else {
        ("The network policy blocked this host for", "Allow for this sandbox")
    };
    let answers = if blocked.sent {
        ui::row().key("answers").child(ui::text(spans(&[("Changing the policy…", "muted")])).key("sent"))
    } else {
        ui::row()
            .key("answers")
            .gap("sm")
            .wrap(true)
            .child(
                ui::button(allow)
                    .key("allow")
                    .variant("primary")
                    .size("sm")
                    .on_click(Msg::AllowHost(blocked.host.clone())),
            )
            .child(
                ui::button("Dismiss")
                    .key("dismiss")
                    .variant("quiet")
                    .size("sm")
                    .on_click(Msg::DismissHost(blocked.host.clone())),
            )
    };
    ui::card()
        .key(format!("blocked-{}", blocked.host))
        .role("agent.request")
        .tone("warning")
        .icon("globe")
        .head(format!("Network access to {}", blocked.host))
        .child(ui::text(spans(&[(&format!("{why} the sandbox {}.", info.sandbox), "muted")])).key("why"))
        .child(answers)
        .into()
}

/// Setup's question, with what led to it and a button per answer.
fn question_card(t: &Transcript, question: &Question) -> Node<Msg> {
    let (icon, escape) = match question.options.first().map(String::as_str) {
        Some(label) if label.starts_with("Replace —") => ("settings", "aborts"),
        Some(label) if label.starts_with("Adopt —") => ("folder-plus", "aborts"),
        Some("Keep") if question.text.contains("conversation history") => ("history", "aborts"),
        Some("Keep") => ("save", "aborts"),
        Some(label) if label.contains("signing in") || label.starts_with("Sign in") => ("key", "skips sign-in"),
        Some(label) if label.starts_with("Recreate it now") => ("revert", "keeps this sandbox"),
        Some(label) if label.starts_with("Restart it —") => ("revert", "keeps the older daemon"),
        _ => ("help", "aborts"),
    };
    let mut card =
        ui::card().key("question").role("agent.request").tone("warning").icon(icon).head(question.text.clone());
    let context: Vec<&str> = t
        .setup
        .steps
        .iter()
        .rev()
        .find(|s| s.status == StepStatus::Running)
        .map(|s| s.notes.iter().map(String::as_str).collect())
        .unwrap_or_default();
    if !context.is_empty() {
        card = card.child(ui::text(context.join("\n")).key("context").tone("muted").prop("wrap", "word"));
    }
    let options = question.options.iter().enumerate().map(|(i, option)| {
        let (label, detail) = option.split_once(" — ").unwrap_or((option, ""));
        let button = ui::button(label).key("b").keys([(i + 1).to_string()]).on_click(Msg::Choose(i));
        let button = if i == 0 { button.variant("primary") } else { button };
        ui::row().key(i).gap("sm").align("center").child(button).child(ui::text(spans(&[(detail, "muted")])).key("d"))
    });
    card = card.child(ui::col().key("options").gap("xs").children(options));
    let count = question.options.len();
    let keys = if count == 1 { "1".into() } else { format!("1–{count}") };
    let hint = format!("{keys} picks · Enter takes the first · Esc {escape}");
    card.child(ui::text(spans(&[(&hint, "muted")])).key("hint")).into()
}

fn plan(t: &Transcript) -> Node<Msg> {
    let items = t
        .plan
        .iter()
        .enumerate()
        .map(|(i, entry)| ChecklistItem {
            id: format!("p{i}"),
            text: entry.content.clone().into(),
            status: Some(
                match entry.status.as_str() {
                    "completed" => "done",
                    "in_progress" => "active",
                    _ => "pending",
                }
                .into(),
            ),
            note: None,
        })
        .collect();
    // A plan that is all done folds to its title, as omp's todo phases do.
    let collapsed = t.plan.iter().all(|e| e.status == "completed");
    let done = t.plan.iter().filter(|e| e.status == "completed").count();
    let phase = Phase {
        id: "plan".into(),
        title: Some(format!("Plan · {done}/{}", t.plan.len()).into()),
        collapsed: Some(collapsed),
        items,
    };
    ui::checklist().key("plan").role("omp.hud.todo").mode("hud").phases(vec![phase]).into()
}

/// The live line above the composer, as omp's loader: spinner, elapsed, what is going on.
fn working(t: &Transcript, info: &Info) -> Option<Node<Msg>> {
    let (key, label) = match t.turn {
        _ if t.question.is_some() => return None,
        Turn::Setup => {
            let step = t.setup.steps.iter().rev().find(|s| s.status == StepStatus::Running);
            ("setup".to_string(), step.map_or_else(|| "Setting up".to_string(), |s| s.title.clone()))
        }
        Turn::Starting if t.next_model.is_some() => {
            ("switch".into(), format!("Switching to {}", t.next_model.as_ref().unwrap().name))
        }
        Turn::Starting => match &t.resuming {
            Some(title) => ("resuming".to_string(), format!("Resuming {title}")),
            None => ("starting".to_string(), format!("Starting {}", info.product)),
        },
        Turn::Working if t.permission.is_none() => {
            let label = match (t.running_tool(), t.entries.last()) {
                (Some(tool), _) => match &tool.target {
                    _ if let Some(summary) = tool.summary() => summary.to_string(),
                    Some((target, _)) => format!("{} {target}", tool_verb(tool)),
                    None => tool.title.clone(),
                },
                (None, Some(Entry::Agent(_))) => "Writing…".to_string(),
                (None, Some(Entry::Subagent(_) | Entry::AgentEnded { .. })) if let Some(who) = agents::waiting(t) => {
                    who
                }
                _ => "Thinking…".to_string(),
            };
            // A new elapsed clock per turn.
            let turn = t.entries.iter().filter(|e| matches!(e, Entry::User(..))).count();
            let label = match &t.next_model {
                Some(model) => format!("{label} · {} next", model.name),
                None => label,
            };
            (format!("turn{turn}"), label)
        }
        _ => return None,
    };
    let label: String = label.chars().take(60).collect();
    let row = ui::row()
        .key("working")
        .role("omp.working")
        .prop("chatPart", "working")
        .align("center")
        .gap("sm")
        .child(ui::spinner().style("starburst").tone("accent").key("spinner"))
        .child(ui::elapsed().age(0i64).format("short").key(key))
        .child(ui::text("·").role("omp.working.sep").key("sep"))
        .child(ui::shimmer(label).role("omp.working.label").key("label"))
        .child(ui::row().grow(1.0).key("fill"));
    // As omp's loader: what stops the turn, at the line's end.
    let row = if t.turn == Turn::Working {
        row.child(
            ui::row()
                .key("stop")
                .role("omp.working.stop")
                .gap("xs")
                .align("center")
                .title("Stop the turn")
                .child(ui::kbd(["esc"]).key("k"))
                .child(ui::text(spans(&[("Stop", "muted")])).key("t"))
                .on_click(Msg::Stop),
        )
    } else {
        row
    };
    Some(row.into())
}

/// The floating composer: the editor and a bar of the
/// session's facts. Its roles are sand's own, but it is Tern's composer by its
/// `composerPart`s (Tern's "Composer capabilities"), with `foldUnfocused` off
/// so it stays put when the pane is not typed in. `STYLE` draws it with the
/// face Tern gives omp's.
fn composer_node(t: &Transcript, composer: &Composer, info: &Info) -> Node<Msg> {
    let placeholder = match t.turn {
        _ if t.queue_edit.is_some() => "Enter saves · Esc cancels".to_string(),
        _ if t.question.is_some() => "Answer the question above".to_string(),
        _ if !t.queue.is_empty() && t.turn != Turn::Idle => "Another follow-up? It waits its turn".to_string(),
        Turn::Setup | Turn::Starting => format!("Ask {} anything — it is sent once the agent is ready", info.product),
        _ if t.permission.is_some() => "Enter allows · Esc denies".to_string(),
        Turn::Idle | Turn::Working if t.viewing.is_some() => {
            format!("Message {} — goes to the main conversation", info.product)
        }
        Turn::Working => format!("Esc stops {} · Enter queues · Ctrl+Enter sends now", info.product),
        Turn::Idle => format!("Ask {} anything — / for commands", info.product),
        Turn::Exited => "Enter closes".to_string(),
    };
    let editor = ui::editor()
        .key("input")
        .text(composer.draft.clone())
        .cursor(composer.cursor_utf16())
        .placeholder(placeholder)
        .sendable(t.turn == Turn::Idle && t.queue_edit.is_none())
        // Always a line of its own, however empty, as omp's.
        .min(Bound::h(Extent::Lines(1.0)))
        .max_lines(12u32)
        .on_send(|text| Msg::Send(text.to_owned()))
        .on_edit(|e| Msg::Edit { from: e.from, to: e.to, text: e.text.clone(), cursor: e.cursor, len: e.len })
        .on_undo(Msg::Undo)
        .on_focus(Msg::Focus);
    let editor = match composer.anchor_utf16() {
        Some(anchor) => editor.anchor(anchor),
        None => editor,
    };
    // A command typed whole, marked as one that runs: no completion says so.
    let mut decor = Vec::new();
    if let Some(range) = commands::recognized(&composer.draft, &t.commands) {
        let utf16 = |at: usize| composer.draft[..at].encode_utf16().count();
        let s = "accent strong".to_string();
        decor.push(ui::Decor { from: utf16(range.start), to: utf16(range.end), s, fx: None, blob: None });
    }
    // Pastes' placeholders in bold, to tell them from typed text.
    for (from, to) in composer.placeholders_utf16() {
        decor.push(ui::Decor { from, to, s: "strong".to_string(), fx: None, blob: None });
    }
    let editor = if decor.is_empty() { editor } else { editor.decor(decor) };
    // The rest of the highlighted command, faint after the caret.
    let completions = if composer.dismissed || composer.has_selection() {
        Vec::new()
    } else {
        commands::complete(&composer.draft, &t.commands)
    };
    let editor = match completions.get(composer.pick.min(completions.len().saturating_sub(1))) {
        Some(command) if composer.at_end() => {
            let typed = composer.draft.trim_start_matches('/').len();
            editor.ghost(command.name.get(typed..).unwrap_or_default().to_string())
        }
        _ => editor,
    };
    // Tern's composer (its documented parts, not omp's roles): it folds, fits
    // and answers as Tern's own. It stays open when the pane is not typed in.
    let mut col =
        ui::col().key("composer").role("sand.composer").prop("composerPart", "composer").prop("foldUnfocused", false);
    if let Some(agent) = t.viewed() {
        col = col.child(agents::viewing(agent));
    }
    if let Some(node) = t.permission.as_ref().and_then(|p| approval(t, p)) {
        col = col.child(node);
    }
    let pastes = composer.paste_chips();
    if !pastes.is_empty() {
        let chips = pastes.into_iter().map(|(id, (size, editing))| {
            let label = if editing { format!("Editing paste #{id}") } else { format!("Paste #{id}") };
            let chip = ui::attachment(label).key(id).variant("chip").mime("text/plain").size(size as u64);
            if editing {
                chip
            } else {
                chip.actions(vec![IconAction::new("edit").icon("pencil").title("Edit in a split")])
                    .on_action("edit", Msg::EditPaste(id))
            }
        });
        col = col.child(
            ui::row()
                .key("pastes")
                .role("sand.pastes")
                .prop("composerPart", "attachments")
                .wrap(true)
                .gap("sm")
                .children(chips),
        );
    }
    if !composer.images.is_empty() {
        col = col.child(attachments("images", &composer.images, true).prop("composerPart", "attachments"));
    }
    col.children(context_bar(t)).child(editor).child(bar(t, info)).into()
}

/// A dismissible error or warning in the dock above the composer.
fn composer_alert(alert: &Alert) -> Node<Msg> {
    let icon = if alert.tone == "error" { "x-circle" } else { "warn" };
    ui::row()
        .key("alert")
        .role("sand.composer.alert")
        .tone(alert.tone)
        .gap("sm")
        .align("center")
        .child(ui::icon(icon).tone(alert.tone).key("i"))
        .child(ui::text(alert.text.clone()).key("t").prop("wrap", "word").grow(1.0))
        .child(ui::button("✕").key("dismiss").variant("quiet").size("sm").title("Dismiss").on_click(Msg::DismissAlert))
        .into()
}

/// The tool waiting for permission, asked as omp asks it: over the editor,
/// which keeps the typing, a list of the agent's options (↑↓ choose, Enter
/// picks) and Deny and Approve.
fn approval(t: &Transcript, permission: &Permission) -> Option<Node<Msg>> {
    let tool = t.permission_tool(permission)?;
    let title = match &tool.target {
        Some((target, _)) => format!("{} {target}", tool_verb(tool)),
        None if tool.title.is_empty() => tool_verb(tool).to_string(),
        None => tool.title.clone(),
    };
    let mut asked = vec![("Allow ", ""), (title.as_str(), "strong")];
    if let Some(agent) = permission.agent.as_ref().and_then(|id| t.agent(id)) {
        asked.extend([(" for ", ""), (agent.name.as_str(), "strong")]);
    }
    asked.push(("?", ""));
    let serial = permission.serial;
    let key = format!("approval{serial}");
    let mut node = ui::col()
        .key(key.clone())
        .role("sand.approval")
        .gap("md")
        .child(ui::text(spans(&asked)).key("title").role("omp.approval.title").tone("accent"));
    let details = if tool.kind == "execute" { tool.summary().unwrap_or_default() } else { tool.title.as_str() };
    if !details.is_empty() && details != title {
        node = node.child(
            ui::text(spans(&[(details, "muted")])).key("details").role("omp.approval.details").prop("truncate", "end"),
        );
    }
    let selected = permission.selected.min(permission.options.len().saturating_sub(1));
    if !permission.options.is_empty() {
        let items = permission.options.iter().enumerate().map(|(i, option)| {
            let deny = option.kind.starts_with("reject");
            let label = if option.name.is_empty() { option.kind.replace('_', " ") } else { option.name.clone() };
            ui::item(label).key(format!("o{i}")).role("omp.approval.choice").tone(if deny { "error" } else { "accent" })
        });
        let prefix = format!("{COMPOSER}.{key}.choices.o");
        node = node.child(
            ui::list()
                .key("choices")
                .role("omp.approval.choices")
                .selected(format!("{prefix}{selected}"))
                .children(items)
                .on_activate(move |item| {
                    // Ignore a stale or malformed item instead of picking option zero.
                    let index = item.strip_prefix(&prefix).and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
                    Msg::AnswerTool { serial, index }
                }),
        );
    }
    let approve = if permission.options.is_empty() {
        Msg::Answer { serial, approval: Approval::Once }
    } else {
        Msg::AnswerTool { serial, index: selected }
    };
    let actions = ui::row()
        .key("actions")
        .role("omp.actions")
        .align("center")
        .gap("sm")
        .child(ui::text(spans(&[("↑↓ choose · Enter picks · Esc denies", "muted")])).key("hint"))
        .child(ui::row().key("fill").grow(1.0))
        .child(
            ui::button("Deny")
                .key("deny")
                .variant("danger")
                .size("sm")
                .keys(["esc"])
                .on_click(Msg::Answer { serial, approval: Approval::Denied }),
        )
        .child(
            ui::button("Approve")
                .key(format!("approve{selected}"))
                .variant("primary")
                .size("sm")
                .keys(["enter"])
                .on_click(approve),
        );
    Some(node.child(actions).into())
}

/// Tern v1.0.1's app/tern-icons/svg/provider-*.svg and the aliases in
/// app/tern-surface/src/icons.rs. Unknown providers fall back to the harness.
const PROVIDER_LOGOS: &[&str] = &[
    "openai",
    "openai-codex",
    "anthropic",
    "google",
    "gemini",
    "google-vertex",
    "google-antigravity",
    "xai",
    "meta",
    "mistral",
    "deepseek",
    "moonshot",
    "kimi-code",
    "zai",
    "zhipu-coding-plan",
    "minimax",
    "minimax-code",
    "qwen-portal",
    "alibaba-coding-plan",
    "qianfan",
    "stepfun",
    "xiaomi",
    "yandex",
    "gigachat",
    "sakana",
    "sarvam",
    "cohere",
    "perplexity",
    "poolside",
    "inception",
    "liquid",
    "nace",
    "typesafe",
    "nvidia",
    "amazon-bedrock",
    "azure",
    "snowflake",
    "apple-intelligence",
    "github-copilot",
    "gitlab-duo",
    "cursor",
    "devin",
    "kiro",
    "cline-pass",
    "factory-droid",
    "commandcode",
    "charm-hyper",
    "kilo",
    "opencode",
    "opencode-zen",
    "stencil",
    "openrouter",
    "vercel-ai-gateway",
    "cloudflare-ai-gateway",
    "huggingface",
    "groq",
    "cerebras",
    "sambanova",
    "fireworks",
    "together",
    "deepinfra",
    "baseten",
    "friendli",
    "novita",
    "nanogpt",
    "siliconflow",
    "synthetic",
    "venice",
    "coreweave",
    "modal",
    "modular",
    "verda",
    "arkanecloud",
    "helmcode",
    "coralbricks",
    "chutes",
    "singularityapi-dev",
    "abliteration",
    "refuseless",
    "yolo-auto",
    "scaleway",
    "ovhai",
    "gmi-cloud",
    "aimlapi",
    "aiand",
    "zenmux",
    "umans",
    "wafer-serverless",
    "litellm",
    "bifrost",
    "otari",
    "ollama",
    "lm-studio",
    "llama-cpp",
    "vllm",
    "exa",
    "kagi",
    "parallel",
    "tavily",
    "xai-oauth",
    // Aliases in Tern's PROVIDERS.
    "apple",
    "bedrock-mantle",
    "cloudflare-workers-ai",
    "google-ai-ultra",
];

/// Model families by the words in their ids and names, and their maker's logo.
const MODEL_FAMILIES: &[(&[&str], &str)] = &[
    (&["claude", "opus", "sonnet", "haiku", "fable", "anthropic"], "anthropic"),
    (&["gpt", "codex", "openai", "astra", "chatgpt"], "openai"),
    (&["gemini", "gemma", "google"], "gemini"),
    (&["grok", "xai", "x-ai"], "xai"),
    (&["mistral", "codestral", "devstral", "magistral", "ministral", "pixtral"], "mistral"),
    (&["deepseek"], "deepseek"),
    (&["llama"], "meta"),
    (&["kimi", "moonshot"], "kimi-code"),
    (&["glm", "zhipu", "z.ai", "z-ai", "zai"], "zai"),
    (&["minimax"], "minimax"),
    (&["qwen", "qwq", "alibaba", "dashscope"], "qwen-portal"),
    (&["command-r", "command-a", "cohere"], "cohere"),
    (&["sonar", "perplexity"], "perplexity"),
    (&["nemotron"], "nvidia"),
];

/// The icon a model leads with in the picker: its maker's logo, as Tern ships
/// them (`provider:anthropic` for Opus, `provider:openai` for GPT and Astra).
/// By the model's family first, so that Claude through OpenRouter is still
/// Claude; then by a provider its id names (`groq/…`); then by the harness,
/// for an agent whose models are all one maker's (Claude Code's `default`).
/// Otherwise Tern's sparkle.
pub(super) fn model_icon(harness: &str, value: &str, name: &str) -> String {
    // As in Tern's Icon::of_model, check the last path segment before the
    // host. The display name may repeat the whole qualified id.
    let family = |id: &str| {
        let text = id.to_ascii_lowercase();
        let o_series = text.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| matches!(w, "o1" | "o3" | "o4"));
        MODEL_FAMILIES
            .iter()
            .find(|(keys, _)| keys.iter().any(|k| text.contains(k)))
            .map(|(_, logo)| *logo)
            .or(o_series.then_some("openai"))
    };
    let maker = family(value.rsplit('/').next().unwrap_or(value))
        .or_else(|| family(name.rsplit('/').next().unwrap_or(name)))
        .or_else(|| family(value));
    let provider = || {
        let (prefix, _) = value.split_once('/')?;
        let id = prefix.to_lowercase().replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-");
        PROVIDER_LOGOS.iter().find(|l| **l == id).copied()
    };
    let by_harness = || match harness {
        "claude" => Some("anthropic"),
        "codex" => Some("openai"),
        "gemini" => Some("gemini"),
        _ => None,
    };
    match maker.or_else(provider).or_else(by_harness) {
        Some(logo) => format!("provider:{logo}"),
        None => "sparkle".to_string(),
    }
}

/// Keep the keyboard highlight separate from the check on the model in use.
fn model_panel(t: &Transcript, info: &Info, menu: &super::model::ModelMenu) -> Node<Msg> {
    let (_, current) = t.choices(Setting::Model);
    let matches = t.model_matches(&info.harness);
    let searching = !menu.query.trim().is_empty();
    let empty = if menu.tab == Tab::Favourites && !searching {
        "No favourites yet. Star a model to add it."
    } else {
        "No models match"
    };
    let mut list = ui::list().key("list").role("sand.models.list").max_lines(9).empty(empty);
    if !matches.is_empty() {
        let active = menu.active.min(matches.len() - 1);
        list = list.selected(format!("layer.models.frame.body.list.m{active}"));
    }
    let items = matches.into_iter().enumerate().map(|(i, row)| {
        let (other, harness, model) = (row.other, row.harness.as_str(), &row.choice);
        let mut item =
            ui::item(model.name.clone()).key(format!("m{i}")).role("sand.models.choice").icon(row.icon.clone());
        // Some agents send descriptions only in availableModels.
        let description =
            model.description.as_ref().or_else(|| t.models.iter().find(|m| m.id == model.id)?.description.as_ref());
        if let Some(description) = description {
            item = item.detail(description.clone()).title(description.clone());
        }
        if other {
            item = item.detail(crate::tern::product_name(harness).to_string());
        }
        let mut value = Vec::new();
        if t.preferences.is_default(harness, &model.id) {
            value.push(Span::new("Default ").style("muted"));
        }
        if !other && current == Some(&model.id) {
            value.push(Span::new("✓").style("success"));
        }
        if !value.is_empty() {
            item = item.value(value);
        }
        let id = model.id.clone();
        let pick =
            move |_: &str| if other { Msg::OtherModel(id.clone()) } else { Msg::Pick(Setting::Model, id.clone()) };
        let item = Node::from(item.on_select(pick.clone()).on_activate(pick));
        // Children take the label's place, so the name is one beside the star.
        let Some(favourite) = row.model() else { return item };
        let (hint, icon) = if t.preferences.is_favourite(harness, &model.id) {
            ("Remove from favourites (Ctrl+F)", ui::icon("star").tone("warning"))
        } else {
            ("Add to favourites (Ctrl+F)", ui::icon("star"))
        };
        let star = ui::row().key("star").role("sand.models.star").align("center").title(hint).child(icon.key("i"));
        item.child(ui::text(model.name.clone()).key("name").prop("wrap", "none"))
            .child(star.on_click(Msg::Favourite(favourite)))
    });
    let query = if menu.query.is_empty() {
        spans(&[("Search models…", "muted")])
    } else {
        vec![Span::new(menu.query.clone())]
    };
    let search = ui::row()
        .key("search")
        .role("sand.models.search")
        .align("center")
        .child(ui::icon("search").key("icon"))
        .child(ui::text(query).key("query").prop("wrap", "none"));
    let mut body = ui::col().key("body").role("sand.models.body").child(search).child(list.children(items));
    let (levels, effort) = t.choices(Setting::Effort);
    if levels.len() > 1
        && let Some(index) = levels.iter().position(|level| Some(level.id.as_str()) == effort)
    {
        let name = &levels[index].name;
        let values: Vec<_> = levels.iter().map(|level| level.id.clone()).collect();
        let slider = ui::slider()
            .key("slider")
            .role("sand.models.slider")
            .aria("Reasoning effort")
            .min(0.0)
            .max((levels.len() - 1) as f64)
            .step(1.0)
            .ticks(true)
            .value(index as f64)
            .grow(1.0)
            .title(format!("Reasoning effort: {name}"))
            .on_change(move |change| {
                let step = change.value.as_f64().unwrap_or(index as f64).round() as usize;
                Msg::Pick(Setting::Effort, values[step.min(values.len() - 1)].clone())
            });
        body = body.child(
            ui::row()
                .key("reasoning")
                .role("sand.models.reasoning")
                .align("center")
                .child(ui::icon("brain").key("icon").title("Reasoning effort"))
                .child(slider)
                .child(
                    ui::row()
                        .key("level")
                        .role("sand.models.level")
                        .align("center")
                        .child(ui::effort(effort_level(name)).key("ring"))
                        .child(ui::text(name.clone()).key("name").prop("wrap", "none")),
                ),
        );
    }
    if let Some(now) = t.as_default(&info.harness) {
        body = body.child(default_row(&now, t.preferences.default.as_ref()));
    }
    let frame = ui::row()
        .key("frame")
        .role("sand.models.frame")
        .align("stretch")
        .child(model_tabs(t, info, (!searching).then_some(&menu.tab)))
        .child(body);
    ui::overlay()
        .key("models")
        .role("sand.models")
        .anchor(ui::Anchor::Node { id: "dock.composer.bar.model".into(), above: true })
        .size("md")
        .actions(ui::Actions::new().outside("close"))
        .on_action("close", Msg::ModelMenu(false))
        .child(frame)
        .into()
}

/// The picker's tabs, down its left side: the favourites, then each provider.
/// `shown` is the one listed; a search lists every tab's.
fn model_tabs(t: &Transcript, info: &Info, shown: Option<&Tab>) -> Node<Msg> {
    let tab = |key: String, icon: String, name: String, tab: Tab| {
        let on = shown == Some(&tab);
        let row = ui::row()
            .key(key)
            .role("sand.models.tab")
            .align("center")
            .title(name.clone())
            .aria(name)
            .child(ui::icon(icon).key("i"))
            .on_click(Msg::ModelTab(tab));
        if on { row.tone("accent") } else { row }
    };
    let providers = t.model_providers(&info.harness).into_iter().map(|icon| {
        let name = super::models::provider_name(&icon);
        tab(icon.replace(':', "-"), icon.clone(), name, Tab::Provider(icon))
    });
    ui::col()
        .key("tabs")
        .role("sand.models.tabs")
        .child(tab("favourites".into(), "star".into(), "Favourites".into(), Tab::Favourites))
        .children(providers)
        .into()
}

/// What new sessions start with, and the button that makes it `now`, the
/// model and effort in use.
fn default_row(now: &DefaultModel, default: Option<&DefaultModel>) -> Node<Msg> {
    let text = match default {
        Some(default) => format!("Default: {}", default.label()),
        None => "No default model".to_string(),
    };
    let button = if default == Some(now) {
        ui::button("Clear default")
            .title("Start new sessions as the agent's settings say")
            .on_click(Msg::DefaultModel(false))
    } else {
        ui::button("Set as default")
            .title(format!("Start new sessions with {} (Ctrl+S)", now.label()))
            .on_click(Msg::DefaultModel(true))
    };
    ui::row()
        .key("default")
        .role("sand.models.default")
        .align("center")
        .child(ui::text(text).key("t").tone("muted").grow(1.0).prop("wrap", "none"))
        .child(button.key("set").variant("quiet").size("sm"))
        .into()
}

/// Tern's effort level for an effort as the agent names it: `Xhigh`, `extra
/// high` and `x-high` are `xhigh`, `none` is `off`; one Tern has no ring for
/// (the agent's `default`) is `auto`.
fn effort_level(name: &str) -> &'static str {
    match name.to_lowercase().replace(['-', ' ', '_'], "").as_str() {
        "off" | "none" => "off",
        "minimal" => "minimal",
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" | "extrahigh" | "veryhigh" => "xhigh",
        "max" | "maximum" => "max",
        "persistent" => "persistent",
        _ => "auto",
    }
}

/// The effort: Tern's ring, filled as far as the level goes, leading the
/// model's pill. With levels to pick, a click opens `effort_panel` over it,
/// whose rows show each level's ring as this one does (a select's options
/// take only named icons, and Tern has none for the ring).
fn effort_chip(t: &Transcript, text: &str) -> Node<Msg> {
    let (choices, _) = t.choices(Setting::Effort);
    let ring = ui::row()
        .key("effort")
        .role("sand.composer.effort")
        .align("center")
        .child(ui::effort(effort_level(text)).key("ring"));
    if choices.len() > 1 {
        let ring = ring.title(format!("Effort: {text} · click to change")).on_click(Msg::EffortMenu(!t.effort_menu));
        if t.effort_menu { ring.tone("accent").into() } else { ring.into() }
    } else {
        ring.title(format!("Effort: {text}")).into()
    }
}

/// The efforts the agent offers, over the ring: each a row led by its own
/// ring, the one in force highlighted. A pick, a click outside or Esc closes it.
fn effort_panel(t: &Transcript) -> Node<Msg> {
    let (choices, current) = t.choices(Setting::Effort);
    let rows: Vec<Node<Msg>> = choices
        .iter()
        .map(|choice| {
            let (value, name) = (&choice.id, &choice.name);
            // The agent's value names the level more surely than its label.
            let level = match effort_level(value) {
                "auto" => effort_level(name),
                level => level,
            };
            let row = ui::row()
                .key(format!("e-{value}"))
                .role("sand.effort.choice")
                .align("center")
                .title(name.clone())
                .child(ui::effort(level).key("ring"))
                .child(ui::text(name.clone()).key("t").prop("wrap", "none"))
                .on_click(Msg::Pick(Setting::Effort, value.clone()));
            if current == Some(value.as_str()) { row.tone("accent").into() } else { row.into() }
        })
        .collect();
    ui::overlay()
        .key("effort")
        .role("sand.effort")
        .anchor(ui::Anchor::Node { id: EFFORT.to_string(), above: true })
        .size("sm")
        .actions(ui::Actions::new().outside("close"))
        .on_action("close", Msg::EffortMenu(false))
        .child(ui::col().key("levels").role("sand.effort.levels").children(rows))
        .into()
}

/// One fact of the status line: an icon and its text, both in `tone`.
fn fact(key: &str, icon: &str, text: String, tone: &str, title: String) -> Node<Msg> {
    let icon = ui::icon(icon).key("i");
    let text = ui::text(text).key("t").prop("wrap", "none");
    let (icon, text) = if tone.is_empty() { (icon, text) } else { (icon.tone(tone), text.tone(tone)) };
    ui::row().key(key).role("sand.composer.fact").align("center").title(title).child(icon).child(text).into()
}

/// The branch, as Tern's composer shows it: its name, a dot and the count of
/// changed files, the summary on hover. A click opens Tern's git block on the
/// workspace beside sand's pane when sand's plugin can (its menu still offers
/// sand's sheet), else sand's changes sheet.
fn branch_chip(git: &Git, tern_review: Option<&str>) -> Node<Msg> {
    let what = if tern_review.is_some() { "click to review the changes" } else { "click for the changes" };
    let mut chip = ui::row()
        .key("branch")
        .role("sand.composer.branch")
        .align("center")
        .title(format!("{} ({what})", git.summary()))
        .child(ui::icon("branch").key("i"))
        .child(ui::text(git.branch.clone()).key("t").prop("wrap", "none"));
    if !git.changes.is_empty() {
        chip = chip.child(
            ui::text(format!("●{}", git.changes.len())).key("n").role("sand.composer.branch.count").tone("warning"),
        );
    }
    let check = ui::MenuItem::new("check-pr", "Check GitHub pull request").icon("git-pull-request");
    let chip = chip.on_menu("check-pr", Msg::ReadPull);
    let Some(link) = tern_review else {
        return chip.actions(ui::Actions::new().menu(check)).on_click(Msg::ShowChanges).into();
    };
    let here = ui::MenuItem::new("diff-here", "Show the diff in sand").icon("files");
    chip.prop("href", link)
        .actions(ui::Actions::new().click("open").menu(here).menu(check))
        .on_menu("diff-here", Msg::ShowChanges)
        .into()
}

/// Only shown after the user asks GitHub about this checkout.
fn pull_chip(git: &Git) -> Option<Node<Msg>> {
    let chip = ui::row().key("pull").role("sand.composer.pull").align("center");
    Some(match &git.pull {
        super::pull::State::Idle => return None,
        super::pull::State::Reading(_) => chip.title("Checking GitHub…").child(ui::spinner().key("loading")).into(),
        super::pull::State::Ready(pull) => chip
            .title(pull.title.clone())
            .prop("href", pull.url.clone())
            .actions(ui::Actions::new().click("open").menu(ui::MenuItem::new("check-pr", "Refresh pull request")))
            .on_menu("check-pr", Msg::ReadPull)
            .child(ui::icon("git-pull-request").key("i"))
            .child(ui::text(format!("#{}", pull.number)).key("number"))
            .child(ui::text(pull.ci).key("checks").tone(pull.tone))
            .into(),
    })
}

/// The workspace's changes against `HEAD` in a sheet at the right, a card a
/// file with its diff in Tern's diff view; `None` while they are read.
fn changes_sheet(files: Option<&[FileDiff]>, info: &Info) -> Node<Msg> {
    let (head, meta) = match &info.git {
        Some(git) => (format!("Changes on {}", git.branch), git.summary()),
        None => ("Changes".to_string(), String::new()),
    };
    let end = ui::row()
        .key("actions")
        .align("center")
        .child(ui::button("Refresh").key("refresh").variant("quiet").size("sm").on_click(Msg::ShowChanges))
        .child(ui::button("Close").key("close").variant("quiet").size("sm").keys(["esc"]).on_click(Msg::CloseChanges));
    let mut sheet = ui::overlay()
        .key("changes")
        .role("sand.changes")
        .side(ui::OverlaySide::Right)
        .size_fraction(0.55)
        .modal(true)
        .icon("branch")
        .head(head)
        .meta(meta)
        .end(end);
    let files = match files {
        None => return sheet.child(ui::text(spans(&[("Reading the changes…", "muted")])).key("reading")).into(),
        Some([]) => return sheet.child(ui::text(spans(&[("No changes against HEAD.", "muted")])).key("clean")).into(),
        Some(files) => files,
    };
    // Many files: each folded, to open one by one.
    let folded = files.len() > 8;
    for (i, file) in files.iter().enumerate() {
        let change = &file.change;
        let title = match &change.from {
            Some(from) => format!("{} ← {from}", change.path),
            None => change.path.clone(),
        };
        let mut card = ui::card()
            .key(i)
            .role("sand.changes.file")
            .icon("file-code")
            .head(title)
            .meta(change.kind.label())
            .end(ui::text(change.kind.letter()).key("kind").tone(change.kind.tone()))
            .inset(true)
            .collapsible(true)
            .collapsed(folded);
        card = match &file.body {
            DiffBody::Text { text, cut } => {
                let card = card.child(ui::diff().key("diff").path(change.path.clone()).text(text.clone()));
                if *cut {
                    card.child(ui::text(spans(&[("The rest of this diff is too long to show.", "muted")])).key("cut"))
                } else {
                    card
                }
            }
            DiffBody::Binary => card.child(ui::text(spans(&[("Binary file", "muted")])).key("note")),
            DiffBody::Empty => card.child(ui::text(spans(&[("No lines to show", "muted")])).key("note")),
        };
        sheet = sheet.child(card);
    }
    sheet.into()
}

/// What the sandbox is doing while it is not ready for the agent, and its tone.
fn sandbox_state(t: &Transcript) -> Option<(&'static str, &'static str)> {
    match t.turn {
        Turn::Setup if t.setup.failed() => Some(("setup failed", "error")),
        Turn::Setup => Some(("setting up", "pending")),
        Turn::Starting => Some(("starting", "pending")),
        Turn::Exited => Some(("exited", "error")),
        _ => None,
    }
}

fn api_status(info: &Info) -> (&'static str, &'static str) {
    match info.api {
        Some(ApiState::Ok) => ("reachable", "success"),
        Some(ApiState::Blocked) => ("blocked by the network policy", "error"),
        Some(ApiState::Unreachable) => ("unreachable", "error"),
        _ => ("not checked yet", "muted"),
    }
}

/// How the agent signs in. Reported quotas identify a subscription login.
fn sign_in(t: &Transcript, info: &Info) -> &'static str {
    if info.vertex {
        "API (Vertex)"
    } else if t.limits.is_some() {
        "Subscription"
    } else {
        "API"
    }
}

/// The sandbox: its icon, with what it is doing while it is not ready. A
/// click opens its panel.
fn sandbox_button(t: &Transcript, info: &Info) -> Node<Msg> {
    let state = sandbox_state(t);
    let (api, api_tone) = api_status(info);
    let tone = match (state, api_tone) {
        (Some((_, tone)), _) => tone,
        (None, "error") => "error",
        _ if mcp_trouble(info) => "warning",
        _ => "accent",
    };
    let status = state.map_or("running", |(text, _)| text);
    let button = ui::button(state.map_or("", |(text, _)| text))
        .key("sandbox")
        .role("sand.composer.sandbox")
        .tone(tone)
        .icon("box")
        .variant("quiet")
        .size("sm")
        .on(t.sandbox_open)
        .on_click(Msg::SandboxMenu(!t.sandbox_open));
    // The open panel says it all: a tooltip would only cover it.
    let title = if t.sandbox_open {
        "Close the sandbox's panel".to_string()
    } else {
        format!("Sandbox {} · {status} · {} {api}{}", info.sandbox, sign_in(t, info), mcp_summary(info))
    };
    button.title(title).into()
}

/// The sandbox's panel, over its icon: at the head's right what can be done
/// with it once it runs, then its name, how the agent signs in and whether
/// the API answers, the MCP servers with the state of each, and the mounts.
fn sandbox_panel(t: &Transcript, info: &Info) -> Node<Msg> {
    let state = sandbox_state(t);
    let (api, _) = api_status(info);
    let row = |key: String, icon: ui::Icon, label: &str, detail: Option<&str>, tone: Option<&str>| -> Node<Msg> {
        let (mut icon, mut label) = (ui::icon(icon).key("i"), ui::text(label.to_string()).key("t"));
        if let Some(tone) = tone {
            (icon, label) = (icon.tone(tone), label.tone(tone));
        }
        let mut what = ui::col().key("what").role("sand.sandbox.what").child(label);
        if let Some(detail) = detail {
            what = what.child(ui::text(detail.to_string()).key("d").tone("muted"));
        }
        ui::row().key(key).role("sand.sandbox.row").align("center").child(icon).child(what).into()
    };
    let list = |key: &str, head: Option<&str>, rows: Vec<Node<Msg>>| {
        let mut list = ui::col().key(key).role("sand.sandbox.list");
        if let Some(head) = head {
            list = list.child(ui::text(head.to_string()).key("head").role("sand.sandbox.head"));
        }
        list.children(rows)
    };
    let status = state.map_or("running", |(text, _)| text);
    let api = match &info.api_host {
        Some(host) => format!("{api} · {host}"),
        None => api.to_string(),
    };
    let about = vec![
        row("name".into(), "box".into(), &info.sandbox, Some(status), None),
        row("api".into(), "globe".into(), sign_in(t, info), Some(&api), None),
    ];
    let servers = mcp_items(info)
        .into_iter()
        .map(|item| {
            let tone = if item.danger == Some(true) {
                Some("error")
            } else if item.disabled.is_some() {
                Some("muted")
            } else {
                None
            };
            let icon = item.icon.unwrap_or_else(|| "plug".into());
            let label = item.label.as_deref().unwrap_or_default();
            row(item.id.replace('.', "-"), icon, label, item.detail.as_deref(), tone)
        })
        .collect();
    let mut mounts = mount_rows(info);
    if mounts.is_empty() {
        mounts.push(row("none".into(), "folder".into(), "No mounts", None, Some("muted")));
    }
    let mut panel = ui::overlay()
        .key("sandbox")
        .role("sand.sandbox")
        .anchor(ui::Anchor::Node { id: SANDBOX.to_string(), above: true })
        .size("md")
        .head("Sandbox")
        .actions(ui::Actions::new().outside("close"))
        .on_action("close", Msg::SandboxMenu(false));
    if state.is_none() {
        let action = |key: &str, role: &str, icon: &str, text: &str, title: &str, msg: Msg| {
            ui::button(text).key(key).role(role).icon(icon).size("sm").title(title).on_click(msg)
        };
        panel = panel.end(
            ui::row()
                .key("actions")
                .role("sand.sandbox.actions")
                .align("center")
                .child(action(
                    "inspect",
                    "sand.sandbox.inspect",
                    "box",
                    "Inspect sandbox",
                    "Ports, network, mounts and the agent's log",
                    Msg::Inspect,
                ))
                .child(action(
                    "shell",
                    "sand.sandbox.shell",
                    "terminal",
                    "Open shell",
                    "A login shell in the sandbox, in a split at the right",
                    Msg::SandboxShell,
                )),
        );
    }
    panel
        .child(list("about", None, about))
        .child(list("mcp", Some("MCP servers"), servers))
        .child(list("mounts", Some("Mounts"), mounts))
        .into()
}

/// A row for each mount, the primary workspace first: its path, and chips for
/// what it is and whether the sandbox may write to it.
fn mount_rows(info: &Info) -> Vec<Node<Msg>> {
    let primary = info.mounts.primary.as_ref().map(|m| &m.path);
    info.mounts
        .all()
        .enumerate()
        .map(|(i, mount)| {
            let primary = primary == Some(&mount.path);
            let path = mount.path.display().to_string();
            let (mode, may) = match mount.mode {
                Mode::Rw => ("read-write", "The sandbox can change the files here"),
                Mode::Ro => ("read-only", "The sandbox can read the files here, not change them"),
            };
            let what = if primary { "Primary workspace\n" } else { "" };
            let mut row = ui::row()
                .key(format!("mount{i}"))
                .role("sand.sandbox.mount")
                .align("center")
                .title(format!("{path}\n{what}{may}"))
                .child(ui::icon("folder").key("i"))
                .child(ui::text(path).key("t").prop("wrap", "none"));
            if primary {
                row = row.child(ui::badge("primary").key("primary").role("sand.sandbox.chip").tone("accent"));
            }
            row.child(ui::badge(mode).key("mode").role("sand.sandbox.chip")).into()
        })
        .collect()
}

/// Whether an MCP server needs the person: one failed, or one of sbx's waits
/// for its sign-in. The agent's own that lack one (an account's connectors)
/// are the same in every session, so only the menu says so.
fn mcp_trouble(info: &Info) -> bool {
    info.mcp.iter().any(|s| matches!(s.state, McpState::NeedsAuth | McpState::Error))
        || info.agent_mcp.iter().any(|s| s.state == ServerState::Failed)
}

fn mcp_summary(info: &Info) -> String {
    let trouble = if mcp_trouble(info) { ", one needs attention" } else { "" };
    match info.mcp.len() + info.agent_mcp.len() {
        0 => String::new(),
        1 => format!(" · 1 MCP server{trouble}"),
        n => format!(" · {n} MCP servers{trouble}"),
    }
}

/// A row for each MCP server: those sbx puts behind the gateway, then those
/// the agent is connected to itself (the gateway, sand's, its own).
fn mcp_items(info: &Info) -> Vec<ui::MenuItem> {
    let sbx = info.mcp.iter().enumerate().map(|(i, server)| {
        let (icon, detail) = match server.state {
            McpState::Ok => ("check", "connected".to_string()),
            McpState::NeedsAuth => ("warn", format!("needs authorization: sbx mcp auth {}", server.name)),
            McpState::Error => ("x-circle", "failed".to_string()),
            McpState::Unknown => ("help", "not checked yet".to_string()),
        };
        let row = ui::MenuItem::new(format!("mcp.{i}"), server.name.clone()).icon(icon).detail(detail);
        if server.state == McpState::Error { row.danger(true) } else { row }
    });
    let agent = info.agent_mcp.iter().enumerate().map(|(i, server)| {
        let (icon, detail) = match server.state {
            ServerState::Connected => ("check", "connected"),
            ServerState::Connecting => ("clock", "connecting"),
            ServerState::NeedsAuth => ("warn", "needs authorization"),
            ServerState::Failed => ("x-circle", "failed"),
            ServerState::Disabled => ("minus", "disabled"),
            ServerState::Unreported if info.mcp_awaited => ("help", "known after your first message"),
            ServerState::Unreported => ("help", "attached; the agent does not report its state"),
        };
        let row = ui::MenuItem::new(format!("agent-mcp.{i}"), server.name.clone()).icon(icon).detail(detail);
        if server.state == ServerState::Failed { row.danger(true) } else { row }
    });
    let mut rows: Vec<ui::MenuItem> = sbx.chain(agent).collect();
    let none = |text: &str| ui::MenuItem::new("mcp.none", text).icon("plug").disabled(true);
    if info.mcp_awaited && info.agent_mcp.is_empty() {
        rows.push(none("The agent's servers show after your first message"));
    } else if rows.is_empty() {
        rows.push(none("No MCP servers"));
    }
    rows
}

fn limit_tone(used: f64, stale: bool) -> &'static str {
    if stale {
        "muted"
    } else if used >= 100.0 {
        "error"
    } else if used >= 70.0 {
        "warning"
    } else {
        "muted"
    }
}

fn window_label(seconds: u64) -> String {
    match seconds {
        604_800 => "Weekly".into(),
        s if s.is_multiple_of(86_400) => format!("{}-day", s / 86_400),
        s if s.is_multiple_of(3600) => format!("{}-hour", s / 3600),
        s if s.is_multiple_of(60) => format!("{}-minute", s / 60),
        s => format!("{s}-second"),
    }
}

/// Round up to the displayed precision. Return the unit size and the
/// number of units left so the driver can wake at the next change.
fn countdown(at: u64, now: u64) -> Option<(u64, u64)> {
    let seconds = at.checked_sub(now)?;
    let unit = if seconds > 86400 { 3600 } else { 60 };
    (seconds > 0).then(|| (unit, seconds.div_ceil(unit)))
}

pub(super) fn next_countdown_change(t: &Transcript, now: u64) -> Option<u64> {
    if !t.usage {
        return None;
    }
    let others = t.accounts.iter().filter(|a| !a.current).filter_map(|a| a.limits.as_ref());
    let windows = t.limits.iter().flat_map(|l| &l.windows).chain(others.flat_map(|l| &l.windows));
    windows
        .filter_map(|window| {
            let at = window.resets_at?;
            let (unit, left) = countdown(at, now)?;
            Some(at - (left - 1) * unit)
        })
        .min()
}

fn time_left(at: u64, now: u64) -> Option<String> {
    Some(match countdown(at, now)? {
        (3600, hours) => format!("{}d{}h", hours / 24, hours % 24),
        (_, 1440) => "1d0h".to_string(),
        (_, minutes) if minutes < 60 => format!("{minutes}m"),
        (_, minutes) => format!("{}h{}m", minutes / 60, minutes % 60),
    })
}

fn reset_label(at: u64, now: u64) -> Option<String> {
    Some(format!("resets in {}", time_left(at, now)?))
}

/// The session's cost, as omp's: what it bills (`spend`), and a click opens
/// the usage panel; before any cost, a gauge in its place.
fn usage_chip(t: &Transcript, info: &Info) -> Node<Msg> {
    let Some(usd) = t.cost else {
        return ui::row()
            .key("usage")
            .role("sand.composer.usage")
            .prop("composerPart", "usage")
            .align("center")
            .title("Usage")
            .child(ui::icon("gauge").key("i"))
            .on_click(Msg::ShowUsage)
            .into();
    };
    let subscription = t.limits.is_some() && !info.vertex;
    let spend = if subscription {
        json!({"paid": 0.0, "subscription": usd})
    } else {
        json!({"paid": usd, "subscription": 0.0})
    };
    ui::text(spans(&[(&cost(usd), "muted")]))
        .key("usage")
        .role("sand.composer.usage")
        .prop("composerPart", "usage")
        .prop("spend", spend)
        .prop("wrap", "none")
        .title(format!("Session cost {} · click for usage", cost(usd)))
        .on_click(Msg::ShowUsage)
        .into()
}

/// A new clock for each successful read, even when the data is unchanged.
fn updated_ago(at: u64) -> Node<Msg> {
    let age = crate::state::now().saturating_sub(at);
    ui::row()
        .key("updated")
        .role("sand.usage.updated")
        .gap("xs")
        .align("center")
        .child(ui::text(spans(&[("Updated", "muted")])).key("label"))
        .child(ui::elapsed().key(format!("age-{at}")).age((age as i64).saturating_mul(1000)).format("short"))
        .child(ui::text(spans(&[("ago", "muted")])).key("ago"))
        .into()
}

/// The usage panel the cost opens, laid out as omp's own (Tern draws its
/// roles): the session's figures, then the subscription's quotas.
fn usage_panel(t: &Transcript, info: &Info) -> Node<Msg> {
    let stat = |key: &str, label: &str, value: String, sub: String, chart: Option<Node<Msg>>| -> Node<Msg> {
        ui::col()
            .key(key)
            .role("omp.usage.stat")
            .gap("xs")
            .child(ui::text(label.to_string()).key("label").role("omp.usage.stat.label").prop("truncate", "end"))
            .child(
                ui::row()
                    .key("figure")
                    .gap("md")
                    .align("end")
                    .child(ui::text(value).key("value").role("omp.usage.stat.value").prop("truncate", "end"))
                    .children(chart),
            )
            .child(ui::text(spans(&[(&sub, "muted")])).key("sub").role("omp.usage.stat.sub").prop("truncate", "end"))
            .into()
    };
    let subscription = t.limits.is_some() && !info.vertex;
    let (spent, billed) = match t.cost {
        Some(usd) if subscription => (cost(usd), "covered by the subscription".to_string()),
        Some(usd) if info.vertex => (cost(usd), "billed through Vertex AI".to_string()),
        Some(usd) => (cost(usd), "paid through the API".to_string()),
        None => ("—".to_string(), "no cost reported yet".to_string()),
    };
    let (context, window) = match t.context.filter(|(_, size)| *size > 0) {
        Some((used, size)) => {
            (format!("{:.0}%", (used as f64 / size as f64).min(1.0) * 100.0), format!("of {} tokens", compact(size)))
        }
        None => ("—".to_string(), "not reported yet".to_string()),
    };
    let turns = t.entries.iter().filter(|e| matches!(e, Entry::User(..))).count();
    let billed = format!("{turns} prompt{} · {billed}", if turns == 1 { "" } else { "s" });
    let mut stats = ui::row()
        .key("stats")
        .role("omp.usage.stats")
        .wrap(true)
        .child(stat("session", "This session", spent, billed, None))
        .child(stat("context", "Context", context, window, None));
    if let Some(a) = &t.activity {
        let month = a.total(a.today - 29, a.today);
        let spark = ui::chart(ChartKind::Spark)
            .key("spark")
            .role("sand.usage.spark")
            .size("sm")
            .series((a.today - 29..=a.today).map(|d| spark_point(a, d)).collect::<Vec<Point>>());
        stats =
            stats.child(stat("month", "Last 30 days", money(month.cost), requests(month.requests), Some(spark.into())));
        let (value, sub) = match a.busiest() {
            Some((day, d)) => (money(d.cost), format!("{} · {}", short_date(day), requests(d.requests))),
            None => ("—".to_string(), "no activity this year".to_string()),
        };
        stats = stats.child(stat("busiest", "Busiest day", value, sub, None));
    }

    let toolbar = ui::row()
        .key("toolbar")
        .role("sand.usage.toolbar")
        .align("center")
        .gap("md")
        .child(ui::spacer().key("gap").grow(1.0))
        .children(t.activity_updated_at.map(updated_ago))
        .child(
            ui::button("Refresh")
                .key("refresh")
                .size("sm")
                .title("Refresh activity and request a quota check")
                .on_click(Msg::ShowUsage),
        );

    let rows = account_rows(t, info);
    let meta = match rows.len() {
        0 => String::new(),
        1 => "1 account".to_string(),
        n => format!("{n} accounts"),
    };
    let head = ui::row()
        .key("head")
        .role("omp.usage.section")
        .gap("sm")
        .align("center")
        .child(ui::text("Quotas").key("title").role("omp.usage.section.title"))
        .child(ui::spacer().key("gap").grow(1.0))
        .children(t.limits.as_ref().map(|l| updated_ago(l.fetched_at)))
        .child(ui::text(spans(&[(&meta, "muted")])).key("meta").role("omp.usage.section.meta"));
    let quotas: Vec<Node<Msg>> = if rows.is_empty() {
        let why = if info.vertex { "Vertex AI reports no quotas." } else { "No subscription quotas reported." };
        vec![ui::text(spans(&[(why, "muted")])).key("none").role("omp.usage.none").prop("wrap", "word").into()]
    } else {
        rows.iter().map(account_row).collect()
    };
    let quotas = ui::col().key("quotas").role("omp.usage.quotas").child(head).children(quotas);
    ui::overlay()
        .key("usage")
        .role("omp.overlay.usage")
        .anchor(ui::Anchor::Center)
        .size("lg")
        .modal(true)
        .head("Usage")
        .end(ui::button("Close").key("close").variant("quiet").size("sm").keys(["esc"]).on_click(Msg::CloseUsage))
        .child(toolbar)
        .child(stats)
        .child(quotas)
        .child(activity_section(t.activity.as_ref()))
        .into()
}

/// An account as the panel shows it.
struct AccountRow {
    key: String,
    name: String,
    /// Quiet facts under the name.
    facts: Vec<String>,
    limits: Option<Limits>,
    /// In place of the quotas, when there are none.
    none: String,
    current: bool,
    /// Why the figures may be out of date.
    stale: Option<String>,
}

/// The accounts sandd listed, the one in use first; before it did, the
/// session's own when its limits are known.
fn account_rows(t: &Transcript, info: &Info) -> Vec<AccountRow> {
    use crate::accounts::Kind;
    let own = |limits: &Option<Limits>| limits.clone().filter(|_| !info.vertex);
    if t.accounts.is_empty() {
        let name = match crate::usage::Source::of(&info.harness) {
            Some(source) => crate::accounts::provider_name(source.provider).to_string(),
            None => info.product.clone(),
        };
        return own(&t.limits)
            .map(|limits| AccountRow {
                key: info.harness.clone(),
                name,
                facts: vec![],
                stale: limits.stale.then(|| "may be out of date".to_string()),
                limits: Some(limits),
                none: String::new(),
                current: true,
            })
            .into_iter()
            .collect();
    }
    let mut rows: Vec<AccountRow> = t
        .accounts
        .iter()
        .map(|account| {
            let current = if account.kind == Kind::Vertex { info.vertex } else { account.current && !info.vertex };
            let mut limits: Option<Limits> = account.limits.clone().map(Limits::from);
            let mut stale = account.limits.as_ref().and_then(|l| l.stale.clone());
            // The agent reports its own between sandd's reads.
            if current
                && let Some(newer) = own(&t.limits)
                && limits.as_ref().is_none_or(|l| l.fetched_at < newer.fetched_at)
            {
                stale = stale.filter(|_| newer.stale);
                limits = Some(newer);
            }
            let none = match account.kind {
                Kind::Subscription => match &account.why {
                    Some(why) => format!("Quotas: {why}"),
                    None => "Reading the quotas…".to_string(),
                },
                Kind::Connected => "Connected · sand reads no quotas of it".to_string(),
                Kind::Vertex => match t.activity.as_ref().map(|a| a.vertex) {
                    Some(spent) if spent.requests > 0 => {
                        format!(
                            "{} at list prices · {} in the last 30 days",
                            money(spent.cost),
                            requests(spent.requests)
                        )
                    }
                    Some(_) => "No requests in the last 30 days · billed by Google Cloud".to_string(),
                    None => "Billed by Google Cloud".to_string(),
                },
            };
            AccountRow {
                key: account.id.clone(),
                name: account.name.clone(),
                facts: account.detail.iter().cloned().collect(),
                limits,
                none,
                current,
                stale,
            }
        })
        .collect();
    rows.sort_by_key(|row| !row.current);
    // Which of them the chat spends only needs saying when there are others.
    if rows.len() > 1
        && let Some(row) = rows.first_mut().filter(|row| row.current)
    {
        row.facts.push("in use".into());
    }
    rows
}

/// An account: who, its banked resets, and its quota windows.
fn account_row(row: &AccountRow) -> Node<Msg> {
    let now = crate::state::now();
    let stale = row.stale.is_some();
    let windows = row.limits.as_ref().map_or(&[][..], |l| l.windows.as_slice());
    let worst = windows.iter().map(|w| w.used).fold(0.0, f64::max);
    let dot = match limit_tone(worst, stale) {
        "muted" if !stale && !windows.is_empty() => "success",
        tone => tone,
    };
    let meta = |key: &str, text: &str, tone: &str| {
        ui::text(spans(&[(text, tone)])).key(key).role("omp.usage.provider.meta").prop("truncate", "end")
    };
    let mut who = ui::col().key("who").role("omp.usage.provider.head").gap("xs").child(
        ui::row()
            .key("name")
            .gap("sm")
            .align("center")
            .child(ui::text(spans(&[("●", dot)])).key("dot").role("omp.usage.dot"))
            .child(ui::text(row.name.clone()).key("n").role("omp.usage.provider.name")),
    );
    if !row.facts.is_empty() {
        who = who.child(meta("facts", &row.facts.join(" · "), "muted"));
    }
    if let Some(banked) = row.limits.as_ref().and_then(|l| l.banked.as_ref()) {
        let text = format!("{} reset{} banked", banked.count, if banked.count == 1 { "" } else { "s" });
        let left = banked.expires_at.and_then(|at| time_left(at, now));
        let title = match left {
            Some(left) if banked.count == 1 => format!("{text} · expires in {left}"),
            Some(left) => format!("{text} · the first expires in {left}"),
            None => text.clone(),
        };
        who = who.child(meta("banked", &text, "success").title(title));
    }
    if let (Some(why), Some(limits)) = (&row.stale, &row.limits) {
        let age = ago(now.saturating_sub(limits.fetched_at));
        who = who.child(meta("stale", &format!("read {age} ago"), "muted").title(why.clone()));
    }
    let windows: Node<Msg> = if windows.is_empty() {
        ui::text(spans(&[(&row.none, "muted")])).key("none").role("omp.usage.none").prop("wrap", "word").into()
    } else {
        let rows: Vec<Node<Msg>> = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                let used = window.used;
                let tone = limit_tone(used, stale);
                let pct = format!("{}{}%", if stale { "~" } else { "" }, (100.0 - used).round());
                let reset = window.resets_at.and_then(|at| reset_label(at, now)).map(|label| {
                    ui::text(spans(&[(&label, "muted")])).key("reset").role("omp.usage.reset").prop("truncate", "end")
                });
                ui::row()
                    .key(format!("window-{index}"))
                    .role("omp.usage.window")
                    .gap("md")
                    .align("center")
                    .child(
                        ui::text(window_label(window.seconds))
                            .key("label")
                            .role("omp.usage.label")
                            .prop("truncate", "end"),
                    )
                    .child(
                        ui::meter()
                            .key("meter")
                            .value((used / 100.0).clamp(0.0, 1.0))
                            .style("bar")
                            .size("md")
                            .tone(tone),
                    )
                    .child(ui::text(spans(&[(&pct, tone), (" left", "muted")])).key("pct").role("omp.usage.pct"))
                    .children(reset)
                    .into()
            })
            .collect();
        ui::col().key("windows").role("omp.usage.windows").grow(1.0).children(rows).into()
    };
    ui::row().key(row.key.clone()).role("omp.usage.provider").gap("lg").align("start").child(who).child(windows).into()
}

/// How long ago, in its largest unit.
fn ago(seconds: u64) -> String {
    match seconds {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3600 => format!("{}h", s / 3600),
        s => format!("{}m", (s / 60).max(1)),
    }
}

/// A day of the spark of the last 30 days: its cost, and what it was.
fn spark_point(a: &Activity, day: i32) -> Point {
    let d = a.day(day);
    Point { value: d.cost, title: Some(day_tip(day, &d)), ..Point::default() }
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `Wed 9 Dec`.
fn short_date(day: i32) -> String {
    let (_, month, d) = activity::civil_from_days(day);
    format!("{} {d} {}", WEEKDAYS[activity::weekday(day) as usize], MONTHS[month as usize - 1])
}

/// `9 Dec 2026`.
fn long_date(day: i32) -> String {
    let (year, month, d) = activity::civil_from_days(day);
    format!("{d} {} {year}", MONTHS[month as usize - 1])
}

/// A cost at API prices; nothing is `$0`, not `<$0.01`.
fn money(usd: f64) -> String {
    if usd <= 0.0 { "$0".to_string() } else { cost(usd) }
}

fn requests(n: u64) -> String {
    format!("{} request{}", thousands(n), if n == 1 { "" } else { "s" })
}

/// A day's tooltip: `Wed 9 Dec 2026 · $4.09 · 119 requests`.
fn day_tip(day: i32, d: &activity::Day) -> String {
    let (year, ..) = activity::civil_from_days(day);
    let date = format!("{} {year}", short_date(day));
    if d.requests == 0 {
        format!("{date} · no activity")
    } else {
        format!("{date} · {} · {} · {} tokens", money(d.cost), requests(d.requests), compact(d.tokens))
    }
}

/// How many weeks the activity grid shows: a year's, this one last.
const WEEKS: i32 = 53;

/// The intensities of the grid's legend, and of its cells.
const LEVELS: [f64; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];

/// The agents' activity of the past year, a week per column and a day per
/// row (Monday first), as omp draws it: each day's cost at API prices, in
/// four steps of the busiest day's; without any cost (models sand has no
/// price for), its requests.
fn activity_section(a: Option<&Activity>) -> Node<Msg> {
    let section = ui::col().key("activity").role("sand.usage.activity");
    let head = |meta: String| {
        ui::row()
            .key("head")
            .role("omp.usage.section")
            .gap("sm")
            .align("center")
            .child(ui::text("Activity").key("title").role("omp.usage.section.title"))
            .child(ui::spacer().key("gap").grow(1.0))
            .child(ui::text(spans(&[(&meta, "muted")])).key("meta").role("omp.usage.section.meta"))
    };
    let Some(a) = a else {
        let reading = "Reading the agents' history in every sandbox…";
        return section
            .child(head(String::new()))
            .child(ui::text(spans(&[(reading, "muted")])).key("none").role("omp.usage.none"))
            .into();
    };
    let first = a.today - activity::weekday(a.today) as i32 - (WEEKS - 1) * 7;
    let by_cost = a.days.iter().any(|(_, d)| d.cost > 0.0);
    let measure = |d: &activity::Day| if by_cost { d.cost } else { d.requests as f64 };
    let most = a.days.iter().map(|(_, d)| measure(d)).fold(0.0, f64::max);
    let level = |d: &activity::Day| -> f64 {
        let v = measure(d);
        if d.requests == 0 || most <= 0.0 {
            return 0.0;
        }
        LEVELS.into_iter().skip(1).find(|l| v / most <= *l + 1e-9).unwrap_or(1.0)
    };
    let mut cells: Vec<Vec<Option<f64>>> = vec![Vec::new(); 7];
    let mut tips: Vec<Vec<Option<String>>> = vec![Vec::new(); 7];
    let mut cols = Vec::new();
    let mut last_month = 0;
    for week in 0..WEEKS {
        let monday = first + week * 7;
        let (_, month, _) = activity::civil_from_days(monday);
        if month != last_month {
            cols.push(ChartCol { at: week as u32, label: MONTHS[month as usize - 1].to_string() });
            last_month = month;
        }
        for (row, day) in (monday..monday + 7).enumerate() {
            if day > a.today {
                cells[row].push(None);
                tips[row].push(None);
            } else {
                let d = a.day(day);
                cells[row].push(Some(level(&d)));
                tips[row].push(Some(day_tip(day, &d)));
            }
        }
    }
    let rows: Vec<String> = ["M", "", "W", "", "F", "", ""].map(str::to_string).to_vec();
    let grid = ui::chart(ChartKind::Heatmap)
        .key("grid")
        .role("sand.usage.heatmap")
        .rows(rows)
        .cols(cols)
        .cells(cells)
        .tips(tips);

    let year = a.total(first, a.today);
    let (active, streak) = a.streaks();
    let summary = if active == 0 {
        "No activity in the past year".to_string()
    } else {
        format!(
            "{} · {} · {active} active day{} · longest streak {streak} day{}",
            money(year.cost),
            requests(year.requests),
            if active == 1 { "" } else { "s" },
            if streak == 1 { "" } else { "s" },
        )
    };
    let legend = ui::chart(ChartKind::Heatmap)
        .key("scale")
        .role("sand.usage.legend")
        .cells(vec![LEVELS.into_iter().map(Some).collect::<Vec<_>>()]);
    let foot = ui::row()
        .key("foot")
        .role("sand.usage.activity.foot")
        .gap("sm")
        .align("center")
        .child(ui::text(spans(&[(&summary, "muted")])).key("summary").prop("truncate", "end"))
        .child(ui::spacer().key("gap").grow(1.0))
        .child(ui::text(spans(&[("Less", "muted")])).key("less"))
        .child(legend)
        .child(ui::text(spans(&[("More", "muted")])).key("more"));
    let what = if by_cost { "at API prices, " } else { "" };
    section
        .child(head(format!("{} – {}", long_date(first), long_date(a.today))))
        .child(ui::col().key("calendar").gap("md").child(grid).child(foot))
        .title(format!("What the agents in every sandbox did, {what}from the history sand keeps"))
        .into()
}

/// One of sand's own notifications, in the status line's bell.
#[derive(Clone, Debug, PartialEq)]
struct Notice {
    /// The menu row's id, which `action` sends.
    id: &'static str,
    icon: &'static str,
    text: String,
    detail: String,
    /// Waiting on the person: the bell turns amber and pulses until it is
    /// opened, which marks it seen under this key.
    pressing: bool,
    seen: &'static str,
    /// What clicking it does; `None` for news that asks nothing.
    msg: Option<Msg>,
}

/// sand's notifications, the most pressing first; one already seen in the
/// bell no longer presses.
fn notices(t: &Transcript, info: &Info) -> Vec<Notice> {
    let mut notices = Vec::new();
    if let Some(image) = &info.image {
        notices.push(if image.ready {
            Notice {
                id: "image",
                icon: "download",
                text: "A newer sandbox image is ready".to_string(),
                detail: "Click to restart sand on it".to_string(),
                pressing: true,
                seen: "image-ready",
                msg: Some(Msg::OfferImage),
            }
        } else {
            Notice {
                id: "image",
                icon: "download",
                text: format!("Downloading a newer sandbox image ({})", image.text),
                detail: "Keep working: you are asked once it is ready".to_string(),
                pressing: false,
                seen: "image-download",
                msg: None,
            }
        });
    }
    for notice in &mut notices {
        notice.pressing &= !t.seen_notices.iter().any(|seen| seen == notice.seen);
    }
    notices.sort_by_key(|n| !n.pressing);
    notices
}

/// The bell at the status line's right end: how many notifications there
/// are, each a row of its menu, the ones that do something clickable. It
/// pulses while one waits on the person unseen; opening it marks them seen.
fn notices_menu(notices: &[Notice]) -> Node<Msg> {
    let tone = if notices.iter().any(|n| n.pressing) {
        "warning"
    } else if notices.is_empty() {
        "muted"
    } else {
        "accent"
    };
    let mut menu = ui::menu()
        .key("notices")
        .role("sand.notices")
        .tone(tone)
        .icon("bell")
        .trigger("quiet")
        .size("sm")
        .align("end")
        .title(match notices.len() {
            0 => "No notifications from sand".to_string(),
            1 => "1 notification from sand".to_string(),
            n => format!("{n} notifications from sand"),
        })
        .item(ui::MenuEntry::header("Notifications"));
    if !notices.is_empty() {
        menu = menu.text(notices.len().to_string());
    }
    let unseen: Vec<String> = notices.iter().filter(|n| n.pressing).map(|n| n.seen.to_string()).collect();
    // Opened, it closes the permissions' panel too (see `Driver::apply_msg`).
    menu = if unseen.is_empty() {
        menu.on_toggle(|_| Msg::AccessMenu(false))
    } else {
        menu.on_toggle(move |_| Msg::SeenNotices(unseen.clone()))
    };
    if notices.is_empty() {
        menu = menu.item(ui::MenuItem::new("none", "Nothing new").icon("check").disabled(true));
    }
    for notice in notices {
        let mut row = ui::MenuItem::new(notice.id, notice.text.clone()).icon(notice.icon).detail(notice.detail.clone());
        if notice.msg.is_none() {
            row = row.disabled(true);
        }
        menu = menu.item(row);
        if let Some(msg) = &notice.msg {
            menu = menu.on_action(notice.id, msg.clone());
        }
    }
    menu.into()
}

/// The composer's bar, as omp's: the model, effort and mode pickers and the
/// auto-approve toggle, the directory, branch and sandbox.
/// At the right are the subscription's limits, sand's bell, the
/// cost, which opens the usage panel, and send.
fn bar(t: &Transcript, info: &Info) -> Node<Msg> {
    let mut row = ui::row().key("bar").role("sand.composer.bar").prop("composerPart", "bar").align("center");
    // Tern reads the pane's directory from OSC 7. If sand could not report
    // the workspace, hide the pane's chips and supply our own below.
    if !info.tern_chips {
        row = row.prop("hostChips", Vec::<&str>::new());
    }
    // Until the agent names its model, a spinner holds the chips' place: the
    // host's settings are only a guess, and the agent may pick otherwise.
    if matches!(t.turn, Turn::Setup | Turn::Starting) && t.model_name().is_none() {
        row = row.child(
            ui::row()
                .key("loading")
                .role("sand.composer.loading")
                .align("center")
                .title("Waiting for the agent's model and effort")
                .child(ui::spinner().tone("muted").key("spin")),
        );
    } else {
        row = row.child(model_chip(t, info));
    }
    // What the agent, and the host's actions, may do without asking: one shield.
    row = row.child(access_button(t));

    // Where it runs, when Tern's chips do not say: the directory, then the branch.
    if !info.tern_chips {
        if let Some(workspace) = &info.workspace {
            row = row.child(fact("workspace", "folder", workspace.clone(), "", workspace.clone()));
        }
        if let Some(git) = &info.git {
            row = row.child(branch_chip(git, info.tern_review.as_deref()));
        }
    }
    // sand's own chips, as omp's extras: Tern puts its chips just before
    // this part, so the sandbox follows the pull request. It fills the bar,
    // which leaves the rest at the right.
    let mut extras =
        ui::row().key("where").role("sand.composer.where").prop("composerPart", "extras").align("center").grow(1.0);
    // Tern v1.0.1's Session::shows_checkout requires an omp.* surface.
    // sand.session supplies its own branch unless the host signals otherwise.
    if info.tern_chips
        && !info.checkout_shown
        && let Some(git) = &info.git
    {
        extras = extras.child(branch_chip(git, info.tern_review.as_deref()));
    }
    if !(info.tern_chips && info.checkout_shown)
        && let Some(chip) = info.git.as_ref().and_then(pull_chip)
    {
        extras = extras.child(chip);
    }
    extras = extras.child(sandbox_button(t, info));
    row = row.child(extras).child(
        ui::button("")
            .key("settings")
            .icon("gear")
            .size("sm")
            .variant("quiet")
            .role("sand.composer.settings")
            .title("Sand settings (/settings)")
            .on_click(Msg::Settings(super::settings::Action::Open)),
    );
    row = row.child(notices_menu(&notices(t, info))).child(usage_chip(t, info));
    if t.queue_edit.is_some() {
        return row.into();
    }
    let action = if t.turn == Turn::Working {
        ui::row()
            .key("stop")
            .role("sand.composer.stop")
            .title("Stop (Esc)")
            .gap("xs")
            .align("center")
            .child(ui::icon("stop").key("i"))
            .on_click(Msg::Stop)
    } else {
        ui::row()
            .key("send")
            .role("sand.composer.send")
            .title("Send")
            .gap("xs")
            .align("center")
            .child(ui::kbd(["enter"]).key("k"))
            .on_click(Msg::Submit)
    };
    row.child(action).into()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::log::Line;
    use crate::mounts::Mount;

    fn info() -> Info {
        Info {
            harness: "claude".into(),
            product: "Claude Code".into(),
            sandbox: "claude-app".into(),
            workspace: Some("~/src/app".into()),
            workspace_dir: None,
            mounts: MountSet::from_list(vec![Mount::rw("/src/app")]),
            mcp: vec![McpStatus { name: "github".into(), state: McpState::NeedsAuth }],
            agent_mcp: vec![Server { name: "sand".into(), state: ServerState::Connected }],
            mcp_awaited: false,
            api: Some(ApiState::Ok),
            api_host: Some("api.anthropic.com".into()),
            vertex: false,
            git: Some(Git { branch: "main".into(), ..Git::default() }),
            model: Some("opus".into()),
            effort: Some("high".into()),
            image: None,
            tern_review: None,
            tern_chips: false,
            checkout_shown: false,
            tern_tray: false,
            agent: Some(("Claude Agent".into(), "0.116.0".into())),
            verbose: true,
            dirs: None,
            prompts: None,
        }
    }

    /// The rows of the sandbox's panel but its mounts: the icon, label and detail of each.
    fn sandbox_rows(t: &Transcript, info: &Info) -> Vec<(String, String, String)> {
        fn gather(node: &Node<Msg>, rows: &mut Vec<(String, String, String)>) {
            if node.props().get("role").is_some_and(|r| r == "sand.sandbox.row") {
                let text = |n: Option<&Node<Msg>>, prop: &str| {
                    n.and_then(|n| n.props()[prop].as_str()).unwrap_or_default().to_string()
                };
                let (icon, what) = (&node.child_nodes()[0], node.child_nodes()[1].child_nodes());
                rows.push((text(Some(icon), "name"), text(what.first(), "text"), text(what.get(1), "text")));
            }
            node.child_nodes().iter().for_each(|child| gather(child, rows));
        }
        let mut rows = Vec::new();
        gather(&sandbox_panel(t, info), &mut rows);
        rows
    }

    /// A region's nodes; for the transcript, those under the header that always leads it.
    fn region(view: &View<Msg>, index: usize) -> &[Node<Msg>] {
        let nodes = view.regions()[index].expect("region").child_nodes();
        match nodes.first() {
            Some(n) if index == 0 && n.props()["role"] == "sand.header" => &nodes[1..],
            _ => nodes,
        }
    }

    fn find<'a>(nodes: &'a [Node<Msg>], role: &str) -> Option<&'a Node<Msg>> {
        nodes.iter().find_map(|n| {
            if n.props().get("role").and_then(Value::as_str) == Some(role) {
                Some(n)
            } else {
                find(n.child_nodes(), role)
            }
        })
    }

    #[test]
    fn tern_draws_the_directory_branch_and_pull_request_when_sand_started_in_the_workspace() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        let t = t;
        let roles = |info: &Info| -> (Vec<String>, Option<Value>) {
            let v = view(&t, &Composer::default(), info);
            let bar = find(region(&v, 1), "sand.composer.bar").unwrap();
            let roles = bar
                .child_nodes()
                .iter()
                .filter_map(|n| n.props().get("role").and_then(|r| r.as_str()).map(str::to_string))
                .filter(|r| r.starts_with("sand.composer.") && !r.ends_with("model") && !r.ends_with("access"))
                .collect();
            (roles, bar.props().get("hostChips").cloned())
        };
        // sand told Tern the workspace: Tern's chips, then sand's extras, led by
        // the branch until Tern says it shows the checkout.
        let mut info = Info { tern_chips: true, ..info() };
        let extras = |info: &Info| -> Vec<String> {
            let v = view(&t, &Composer::default(), info);
            let extras = find(region(&v, 1), "sand.composer.where").unwrap().clone();
            extras.child_nodes().iter().map(|n| n.props()["role"].as_str().unwrap().to_string()).collect()
        };
        let (shown, chips) = roles(&info);
        assert_eq!((chips, shown[0].as_str()), (None, "sand.composer.where"), "every chip of Tern's");
        assert_eq!(extras(&info), ["sand.composer.branch", "sand.composer.sandbox"]);
        info.checkout_shown = true;
        assert_eq!(extras(&info), ["sand.composer.sandbox"]);
        // Without OSC 7, show our own directory and branch even if Tern reports a checkout.
        info.tern_chips = false;
        let (shown, chips) = roles(&info);
        assert_eq!(chips, Some(json!([])));
        assert_eq!(shown[..2], ["sand.composer.fact", "sand.composer.branch"]);
    }

    #[test]
    fn quota_countdowns_use_two_compact_units_until_reset() {
        let label = |seconds: u64| reset_label(100 + seconds, 100);
        assert_eq!(label(3 * 3600 + 13 * 60).as_deref(), Some("resets in 3h13m"));
        assert_eq!(label(114 * 3600).as_deref(), Some("resets in 4d18h"));
        assert_eq!(label(86400).as_deref(), Some("resets in 1d0h"));
        assert_eq!(label(86340).as_deref(), Some("resets in 23h59m"));
        assert_eq!(label(1).as_deref(), Some("resets in 1m"));
        assert_eq!(label(0), None);
    }

    #[test]
    fn codex_quotas_open_without_a_session_cost_and_show_stale_windows() {
        let mut info = info();
        info.harness = "codex".into();
        info.product = "Codex".into();
        let mut t = Transcript::default();
        t.usage = true;
        t.limits = Some(super::super::model::Limits {
            fetched_at: crate::state::now().saturating_sub(120),
            windows: vec![crate::usage::Window { seconds: 7200, used: 31.0, resets_at: Some(1) }],
            stale: true,
            banked: None,
        });
        let v = view(&t, &Composer::default(), &info);
        assert!(find(region(&v, 1), "sand.composer.usage").is_some());
        let panel = region(&v, 2);
        assert_eq!(find(panel, "omp.usage.provider.name").unwrap().props()["text"], "OpenAI");
        assert!(find(panel, "omp.usage.reset").is_none(), "a past reset is no longer upcoming");
        assert_eq!(find(panel, "omp.usage.label").unwrap().props()["text"], "2-hour");
        assert_eq!(find(panel, "omp.usage.pct").unwrap().props()["spans"][0]["t"], "~69%");
    }

    #[test]
    fn the_context_bar_marks_the_compaction_and_opens_what_fills_it() {
        use super::super::context::{Breakdown, Category};
        let category = |id: &str, name: &str, tokens| Category { id: id.into(), name: name.into(), tokens };
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.context = Some((50_000, 200_000));
        t.breakdown = Some(Breakdown {
            categories: vec![
                category("system_prompt", "System prompt", 10_000),
                category("messages", "Messages", 30_000),
            ],
            window: 200_000,
            threshold: Some(160_000),
        });
        t.context_open = true;
        let v = view(&t, &Composer::default(), &info());
        let bar = find(region(&v, 1), "omp.composer.context").unwrap();
        assert_eq!(bar.props()["title"], "Context 25% used\n50k of 200k tokens\nAuto-compact at 80%");
        assert_eq!(bar.props()["marks"][0]["at"], 0.8);
        let panel = region(&v, 2);
        assert_eq!(find(panel, "omp.context.room").unwrap().props()["text"], "110k left before auto-compaction at 80%");
        let rows = |v: &View<Msg>| -> Vec<(String, String)> {
            let text = |n: &Node<Msg>, i: usize| n.child_nodes()[i].props()["text"].as_str().unwrap().to_string();
            let rows = find(region(v, 2), "sand.context.rows").unwrap();
            rows.child_nodes().iter().map(|r| (text(r, 1), text(r, 2))).collect()
        };
        let expected =
            [("System prompt", "12.5k"), ("Messages", "37.5k"), ("Auto-compact buffer", "40k"), ("Free space", "110k")];
        assert_eq!(rows(&v), expected.map(|(a, b)| (a.to_string(), b.to_string())), "scaled to what is used");

        // Before the agent reports its use, the estimate stands in.
        t.context = None;
        let v = view(&t, &Composer::default(), &info());
        let bar = find(region(&v, 1), "omp.composer.context").unwrap();
        assert_eq!(bar.props()["title"], "Context 20% used\n40k of 200k tokens\nAuto-compact at 80%");
        t.context = Some((50_000, 200_000));

        // Without a breakdown (Codex), the total alone.
        t.breakdown = None;
        t.breakdown_read = Reading::Unsupported;
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(rows(&v), [("Used", "50k"), ("Free space", "150k")].map(|(a, b)| (a.into(), b.into())));
        assert_eq!(find(region(&v, 2), "omp.context.room").unwrap().props()["text"], "150k free");
    }

    #[test]
    fn the_cost_opens_a_usage_panel_of_the_session_and_the_subscriptions_quotas() {
        let mut t = Transcript::default();
        (t.turn, t.cost, t.context) = (Turn::Idle, Some(2.79), Some((80_000, 200_000)));
        t.limits = Some(super::super::model::Limits {
            fetched_at: crate::state::now().saturating_sub(120),
            windows: vec![
                crate::usage::Window { seconds: 18_000, used: 23.4, resets_at: Some(4102444800) },
                crate::usage::Window { seconds: 604_800, used: 91.0, resets_at: None },
            ],
            stale: false,
            banked: None,
        });
        assert_eq!(next_countdown_change(&t, 4102444700), None);
        let v = view(&t, &Composer::default(), &info());
        let bar = find(region(&v, 1), "sand.composer.bar").unwrap();
        let usage = find(bar.child_nodes(), "sand.composer.usage").unwrap();
        assert_eq!(usage.props()["spend"], json!({"paid": 0.0, "subscription": 2.79}), "a subscription pays");
        assert!(find(bar.child_nodes(), "sand.composer.rate").is_none(), "the limits are in the panel");
        // The sandbox's panel names the sign-in.
        assert_eq!(sandbox_rows(&t, &info())[1].1, "Subscription");

        t.usage = true;
        assert_eq!(next_countdown_change(&t, 4102444700), Some(4102444740));
        assert_eq!(next_countdown_change(&t, 4102444740), Some(4102444800));
        assert_eq!(next_countdown_change(&t, 4102444800), None);
        let v = view(&t, &Composer::default(), &info());
        let panel = &region(&v, 2)[0];
        assert_eq!(
            (panel.props()["role"].as_str(), panel.props()["head"].as_str(), panel.props()["modal"].as_bool()),
            (Some("omp.overlay.usage"), Some("Usage"), Some(true))
        );
        let stats = find(panel.child_nodes(), "omp.usage.stats").unwrap();
        let values: Vec<&str> = stats
            .child_nodes()
            .iter()
            .map(|s| s.child_nodes()[1].child_nodes()[0].props()["text"].as_str().unwrap())
            .collect();
        assert_eq!(values, ["$2.79", "40%"]);
        let session = &stats.child_nodes()[0].child_nodes()[2];
        assert_eq!(session.props()["spans"][0]["t"], "0 prompts · covered by the subscription");
        let quotas = find(panel.child_nodes(), "omp.usage.quotas").unwrap();
        let updated = find(quotas.child_nodes(), "sand.usage.updated").unwrap();
        assert!(updated.child_nodes()[1].props()["age"].as_i64().unwrap() >= 120_000);
        let provider = find(quotas.child_nodes(), "omp.usage.provider").unwrap();
        let windows = &provider.child_nodes()[1].child_nodes();
        let rows: Vec<(&str, f64, &str)> = windows
            .iter()
            .map(|w| {
                let c = w.child_nodes();
                (
                    c[0].props()["text"].as_str().unwrap(),
                    c[1].props()["value"].as_f64().unwrap(),
                    c[2].props()["spans"][0]["t"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(rows, [("5-hour", 23.4 / 100.0, "77%"), ("Weekly", 0.91, "9%")]);

        let reset = find(windows[0].child_nodes(), "omp.usage.reset").unwrap();
        assert!(reset.props()["spans"][0]["t"].as_str().unwrap().starts_with("resets in "));
        assert_eq!(windows[0].child_nodes()[2].props()["spans"][1]["t"], " left");
        assert!(find(windows[1].child_nodes(), "omp.usage.reset").is_none());

        // Without limits, it says why there are no quotas.
        t.limits = None;
        let v = view(&t, &Composer::default(), &info());
        let quotas = find(region(&v, 2)[0].child_nodes(), "omp.usage.quotas").unwrap();
        assert!(find(quotas.child_nodes(), "omp.usage.none").is_some());
        // Until sandd sent the activity, it says it is read.
        let section = find(region(&v, 2)[0].child_nodes(), "sand.usage.activity").unwrap();
        assert!(find(section.child_nodes(), "omp.usage.none").is_some());
    }

    #[test]
    fn every_account_has_a_row_with_its_quotas_and_banked_resets() {
        use crate::accounts::{Account, Kind};
        use crate::daemon::proto;
        use crate::usage::{Banked, Quota, Window};
        let now = crate::state::now();
        let account = |id: &str, name: &str, kind| Account {
            id: id.into(),
            name: name.into(),
            detail: None,
            kind,
            current: false,
            limits: None,
            why: None,
        };
        let limits = |used: f64, banked: Option<Banked>, age: u64| {
            let windows = vec![Window { seconds: 18_000, used, resets_at: Some(4102444800) }];
            proto::Limits::new(Quota { windows, banked, ..Default::default() }, now - age)
        };
        let stale = Some("read while a Codex sandbox runs".to_string());
        let mut t = Transcript::default();
        t.usage = true;
        t.accounts = vec![
            Account {
                limits: Some(proto::Limits { stale, ..limits(20.0, None, 7300) }),
                ..account("openai", "OpenAI", Kind::Subscription)
            },
            Account {
                current: true,
                limits: Some(limits(70.0, Some(Banked { count: 1, expires_at: Some(now + 7200) }), 60)),
                ..account("anthropic", "Anthropic", Kind::Subscription)
            },
            Account {
                why: Some("no Claude Code sandbox runs with this login".into()),
                detail: Some("claude-work".into()),
                ..account("anthropic:claude-work", "Anthropic", Kind::Subscription)
            },
            account("xai::key", "xAI", Kind::Connected),
            Account { detail: Some("acme".into()), ..account("vertex", "Vertex AI", Kind::Vertex) },
        ];
        t.activity =
            Some(Activity { vertex: activity::Day { cost: 12.5, requests: 40, tokens: 9 }, ..Default::default() });
        /// Each row's name, what is under it, and its first quota or why it has none.
        fn rows(t: &Transcript, info: &Info) -> Vec<(String, Vec<String>, String)> {
            let v = view(t, &Composer::default(), info);
            let quotas = find(region(&v, 2)[0].child_nodes(), "omp.usage.quotas").unwrap();
            let text = |n: &Node<Msg>| n.props()["spans"][0]["t"].as_str().unwrap().to_string();
            let row = |row: &Node<Msg>| {
                let who = row.child_nodes()[0].child_nodes();
                let quota = find(row.child_nodes(), "omp.usage.pct").or(find(row.child_nodes(), "omp.usage.none"));
                let name = find(who, "omp.usage.provider.name").unwrap().props()["text"].as_str().unwrap().to_string();
                (name, who[1..].iter().map(text).collect(), text(quota.unwrap()))
            };
            quotas.child_nodes()[1..].iter().map(row).collect()
        }
        let seen = rows(&t, &info());
        let seen: Vec<(&str, Vec<&str>, &str)> = seen
            .iter()
            .map(|(name, under, quota)| (name.as_str(), under.iter().map(String::as_str).collect(), quota.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("Anthropic", vec!["in use", "1 reset banked"], "30%"),
                ("OpenAI", vec!["read 2h ago"], "~80%"),
                ("Anthropic", vec!["claude-work"], "Quotas: no Claude Code sandbox runs with this login"),
                ("xAI", vec![], "Connected · sand reads no quotas of it"),
                ("Vertex AI", vec!["acme"], "$12.50 at list prices · 40 requests in the last 30 days"),
            ]
        );

        // What the agent said since is newer than what sandd read, and keeps the resets it has.
        t.limits = Some(limits(75.0, Some(Banked { count: 2, expires_at: None }), 0).into());
        let first = rows(&t, &info()).remove(0);
        assert_eq!((first.1[1].as_str(), first.2.as_str()), ("2 resets banked", "25%"));

        // On Vertex AI, that is the account in use.
        let vertex = Info { vertex: true, ..info() };
        let first = rows(&t, &vertex).remove(0);
        assert_eq!((first.0.as_str(), first.1), ("Vertex AI", vec!["acme · in use".to_string()]));
    }

    #[test]
    fn the_usage_panel_draws_the_agents_activity_of_the_year() {
        use crate::activity::{Day, days_from_civil};
        let today = days_from_civil(2026, 12, 18); // a Friday
        let busy = days_from_civil(2026, 12, 9); // a Wednesday
        let day = |cost: f64, requests: u64| Day { cost, requests, tokens: 1500 };
        let mut t = Transcript::default();
        t.usage = true;
        t.activity_updated_at = Some(crate::state::now() - 56);
        t.activity =
            Some(Activity { today, days: vec![(busy, day(4.09, 119)), (today, day(0.23, 11))], ..Default::default() });
        let v = view(&t, &Composer::default(), &info());
        let panel = &region(&v, 2)[0];

        let stats = find(panel.child_nodes(), "omp.usage.stats").unwrap();
        let toolbar = find(panel.child_nodes(), "sand.usage.toolbar").unwrap();
        assert_eq!(toolbar.child_nodes().last().unwrap().props()["key"], "refresh");
        let updated = find(toolbar.child_nodes(), "sand.usage.updated").unwrap();
        assert!(updated.child_nodes()[1].props()["age"].as_i64().unwrap() >= 56_000);
        let tile = |key: &str| stats.child_nodes().iter().find(|n| n.props()["key"] == key).unwrap().clone();
        let text = |n: &Node<Msg>, i: usize| n.child_nodes()[i].props()["spans"][0]["t"].as_str().map(str::to_string);
        let month = tile("month");
        assert_eq!(month.child_nodes()[1].child_nodes()[0].props()["text"], "$4.32");
        assert_eq!(text(&month, 2).as_deref(), Some("130 requests"));
        let spark = &month.child_nodes()[1].child_nodes()[1];
        assert_eq!(spark.props()["series"].as_array().unwrap().len(), 30);
        let busiest = tile("busiest");
        assert_eq!(busiest.child_nodes()[1].child_nodes()[0].props()["text"], "$4.09");
        assert_eq!(text(&busiest, 2).as_deref(), Some("Wed 9 Dec · 119 requests"));

        let section = find(panel.child_nodes(), "sand.usage.activity").unwrap();
        let head = find(section.child_nodes(), "omp.usage.section").unwrap();
        assert_eq!(head.child_nodes()[2].props()["spans"][0]["t"], "15 Dec 2025 – 18 Dec 2026");
        assert_eq!(section.child_nodes()[1].props()["gap"], "md");
        let grid = find(section.child_nodes(), "sand.usage.heatmap").unwrap();
        let cells = grid.props()["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 7, "a row a weekday");
        assert!(cells.iter().all(|r| r.as_array().unwrap().len() == 53), "a column a week");
        // The busy Wednesday is the busiest; today is light; tomorrow is not yet.
        assert_eq!(cells[2][51], 1.0);
        assert_eq!((cells[4][52].as_f64(), cells[5][52].as_f64()), (Some(0.25), None));
        assert_eq!(cells[0][0], 0.0);
        assert_eq!(grid.props()["tips"][2][51], "Wed 9 Dec 2026 · $4.09 · 119 requests · 1.5k tokens");
        let cols = grid.props()["cols"].as_array().unwrap();
        assert_eq!((&cols[0]["label"], &cols[1]["label"], &cols[1]["at"]), (&json!("Dec"), &json!("Jan"), &json!(3)));
        assert_eq!(cols.len(), 13);
        let foot = find(section.child_nodes(), "sand.usage.activity.foot").unwrap();
        assert_eq!(
            foot.child_nodes()[0].props()["spans"][0]["t"],
            "$4.32 · 130 requests · 2 active days · longest streak 1 day"
        );
    }

    #[test]
    fn the_pull_chip_links_to_github_and_leaves_the_branch_click_alone() {
        let mut info = info();
        let git = info.git.as_mut().unwrap();
        let branch = branch_chip(git, None);
        assert_eq!(branch.props()["actions"]["menu"][0]["id"], "check-pr");
        assert!(pull_chip(git).is_none());
        git.pull = super::super::pull::State::Ready(super::super::pull::Pull {
            number: 87,
            title: "Test CI".to_owned(),
            ci: "CI passed",
            tone: "success",
            url: "https://github.com/o/r/pull/87".into(),
        });
        let v = view(&Transcript::default(), &Composer::default(), &info);
        let pr = find(region(&v, 1), "sand.composer.pull").unwrap();
        assert_eq!(pr.props()["href"], "https://github.com/o/r/pull/87");
        assert_eq!(pr.props()["actions"]["click"], "open");
        assert_eq!(pr.child_nodes()[2].props()["text"], "CI passed");
    }

    #[test]
    fn the_branch_counts_its_changes_and_opens_them_in_a_sheet() {
        use super::super::git::{Change, ChangeKind};
        let change = |path: &str, kind| Change { path: path.into(), from: None, kind };
        let mut info = info();
        info.git = Some(Git {
            branch: "main".into(),
            upstream: Some("origin/main".into()),
            changes: vec![change("src/a.rs", ChangeKind::Modified), change("b.bin", ChangeKind::Untracked)],
            ..Git::default()
        });
        let mut t = Transcript::default();
        let v = view(&t, &Composer::default(), &info);
        let chip = find(region(&v, 1), "sand.composer.branch").expect("the branch chip");
        let texts: Vec<&str> = chip.child_nodes()[1..].iter().map(|n| n.props()["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["main", "●2"]);
        assert_eq!(
            chip.props()["title"],
            "main · 1 modified · 1 untracked · up to date with origin/main (click for the changes)"
        );

        assert!(chip.props().get("href").is_none(), "without sand's plugin, sand's own sheet");

        // With it, a click opens Tern's git block beside; the menu keeps sand's sheet.
        let reviewing = Info { tern_review: Some("sand-review://beside/2f77".into()), ..info.clone() };
        let v = view(&t, &Composer::default(), &reviewing);
        let chip = find(region(&v, 1), "sand.composer.branch").unwrap();
        assert_eq!(chip.props()["href"], "sand-review://beside/2f77");
        assert_eq!(chip.props()["actions"]["click"], "open");
        assert_eq!(chip.props()["actions"]["menu"][0]["id"], "diff-here");
        assert!(chip.props()["title"].as_str().unwrap().ends_with("(click to review the changes)"));

        // The body, without the slots (`head`, `end`) sent as children.
        let body = |n: &Node<Msg>| -> Vec<Node<Msg>> {
            n.child_nodes()
                .iter()
                .filter(|c| !matches!(c.props()["key"].as_str(), Some("head" | "end")))
                .cloned()
                .collect()
        };
        // While read, the sheet says so; then a card a file, with Tern's diff.
        t.changes = Some(None);
        let v = view(&t, &Composer::default(), &info);
        let sheet = &region(&v, 2)[0];
        assert_eq!(
            (sheet.props()["role"].as_str(), sheet.props()["side"].as_str()),
            (Some("sand.changes"), Some("right"))
        );
        assert_eq!(body(sheet)[0].props()["spans"][0]["t"], "Reading the changes…");
        t.changes = Some(Some(vec![
            FileDiff {
                change: change("src/a.rs", ChangeKind::Modified),
                body: DiffBody::Text { text: "@@ -1 +1 @@\n-a\n+b\n".into(), cut: false },
            },
            FileDiff { change: change("b.bin", ChangeKind::Untracked), body: DiffBody::Binary },
        ]));
        let v = view(&t, &Composer::default(), &info);
        let cards = body(&region(&v, 2)[0]);
        assert_eq!(cards.len(), 2);
        assert_eq!(
            (cards[0].props()["head"].as_str(), cards[0].props()["meta"].as_str()),
            (Some("src/a.rs"), Some("modified"))
        );
        let diff = &body(&cards[0])[0];
        assert_eq!((diff.kind(), diff.props()["path"].as_str()), ("diff", Some("src/a.rs")));
        assert_eq!(diff.props()["text"], "@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(body(&cards[1])[0].props()["spans"][0]["t"], "Binary file");
    }

    #[test]
    fn models_lead_with_their_makers_logo() {
        let icon = |harness: &str, value: &str, name: &str| model_icon(harness, value, name);
        assert_eq!(icon("claude", "opus", "Opus 5.5"), "provider:anthropic");
        assert_eq!(icon("claude", "default", "Default (recommended)"), "provider:anthropic", "by the harness");
        assert_eq!(icon("codex", "astra", "Astra"), "provider:openai");
        assert_eq!(icon("codex", "o4-mini", "o4-mini"), "provider:openai");
        assert_eq!(icon("opencode", "openrouter/anthropic/claude-fable-5-2", "Fable 5.2"), "provider:anthropic");
        assert_eq!(icon("opencode", "google/gemini-3-pro", "Gemini 3 Pro"), "provider:gemini");
        assert_eq!(icon("opencode", "xai/grok-5", "Grok 5"), "provider:xai");
        assert_eq!(icon("opencode", "groq/some-model", "Some model"), "provider:groq", "by the provider it names");
        let hosted = "openai-compatible/deepseek-v3";
        assert_eq!(icon("opencode", hosted, hosted), "provider:deepseek");
        assert_eq!(icon("opencode", "google/gemma", "Gemma"), "provider:gemini");
        assert_eq!(icon("opencode", "moonshot/kimi", "Kimi"), "provider:kimi-code");
        assert_eq!(icon("opencode", "apple/local", "Local"), "provider:apple");
        assert_eq!(icon("opencode", "big-pickle", "Big Pickle"), "sparkle");
        assert_eq!(icon("copilot", "auto", "Auto"), "sparkle");
    }

    #[test]
    fn setup_shows_as_steps_then_folds() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.setup.log(Line::Step("Starting the sandbox".into()), now);
        t.setup.log(Line::Wait("waiting for the sandbox".into()), now);
        let v = view(&t, &Composer::default(), &info());
        let setup = &region(&v, 0)[0];
        assert_eq!((setup.kind(), setup.props()["variant"].as_str()), ("trace", Some("rail")));
        assert_eq!(setup.props()["lines"][0]["detail"], "waiting for the sandbox");
        assert_eq!(setup.props()["lines"][0]["status"], "running");
        let working = find(region(&v, 1), "omp.working").expect("a working line");
        assert_eq!(find(working.child_nodes(), "omp.working.label").unwrap().props()["text"], "Starting the sandbox");
        let sandbox = find(region(&v, 1), "sand.composer.sandbox").unwrap();
        assert_eq!(
            (sandbox.props()["text"].as_str(), sandbox.props()["tone"].as_str()),
            (Some("setting up"), Some("pending"))
        );

        t.setup.finish(now + Duration::from_secs(12));
        t.turn = Turn::Idle;
        let v = view(&t, &Composer::default(), &info());
        let main = region(&v, 0);
        assert_eq!(main[0].props()["variant"], "summary");
        assert_eq!(main[0].props()["summary"], "Set up claude-app in 12.0s · 1 steps");
        assert_eq!(main[1].props()["role"], "omp.welcome");

        // Without `--verbose`, there is no log: only the header and the welcome card.
        let quiet = Info { verbose: false, ..info() };
        let v = view(&t, &Composer::default(), &quiet);
        assert!(find(region(&v, 0), "sand.setup").is_none());
        // The card holds the header then, and is all of the transcript: the
        // opening Tern centers a floating composer in.
        let main = v.regions()[0].unwrap().child_nodes();
        assert_eq!(main.len(), 1, "the card alone");
        assert_eq!(main[0].props()["role"], "omp.welcome");
        assert_eq!(main[0].child_nodes()[0].props()["role"], "sand.header");
        // Unless setup failed.
        t.setup.log(Line::Error("`sbx run` failed".into()), now);
        let v = view(&t, &Composer::default(), &quiet);
        assert!(find(region(&v, 0), "sand.setup").is_some());
    }

    #[test]
    fn the_header_names_the_agent_and_its_version_all_session() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.entries.push(Entry::User("hi".into(), vec![]));
        let v = view(&t, &Composer::default(), &info());
        let header = &v.regions()[0].unwrap().child_nodes()[0];
        assert_eq!(header.props()["role"], "sand.header");
        let wordmark = find(std::slice::from_ref(header), "sand.header.wordmark").unwrap();
        assert_eq!(wordmark.props()["text"], "Claude Code");
        let version = format!("{:?}", find(std::slice::from_ref(header), "sand.header.version").unwrap().props());
        assert!(version.contains("Claude Agent v0.116.0"), "{version}");
        assert!(version.contains(&format!("sand v{}", env!("CARGO_PKG_VERSION"))), "{version}");
    }

    #[test]
    fn the_editor_receives_both_ends_of_a_keyboard_selection_in_utf16() {
        let mut composer = Composer::default();
        composer.set("😀 two");
        composer.key(&tern_sdk::Key { ctrl: true, shift: true, ..tern_sdk::Key::named("left") });
        let v = view(&Transcript::default(), &composer, &info());
        let node = find(region(&v, 1), "sand.composer").unwrap();
        let editor = node.child_nodes().iter().find(|n| n.kind() == "editor").unwrap();
        assert_eq!(editor.props()["anchor"], 6);
        assert_eq!(editor.props()["cursor"], 3);
    }

    #[test]
    fn a_long_paste_says_pasting_again_expands_it() {
        let mut composer = Composer::default();
        composer.key(&tern_sdk::Key { text: Some("a\nb\nc\nd".into()), ..tern_sdk::Key::named("paste") });
        let v = view(&Transcript::default(), &composer, &info());
        let toast = &region(&v, 2)[0];
        assert_eq!((toast.kind(), toast.props()["ttl"].as_u64()), ("toast", Some(8000)));
        assert!(format!("{:?}", toast.props()).contains("Paste again to expand"));
        let chips = find(region(&v, 1), "sand.pastes").unwrap();
        assert_eq!(chips.child_nodes()[0].props()["actions"][0]["act"], "edit");
        let editor = find(region(&v, 1), "sand.composer").unwrap().child_nodes().iter().find(|n| n.kind() == "editor");
        assert_eq!(editor.unwrap().props()["decor"], json!([{"from": 0, "to": 25, "s": "strong"}]), "in bold");
    }

    #[test]
    fn setup_questions_offer_a_button_per_answer() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.setup.log(Line::Step("Sandbox 'x' exists with a different setup".into()), now);
        t.setup.log(Line::Info("mounts: a, b".into()), now);
        t.question = Some(Question {
            text: "How do you want to continue?".into(),
            options: vec!["Replace — make it match".into(), "Abort — leave it".into()],
        });
        let v = view(&t, &Composer::default(), &info());
        let card = &region(&v, 1)[0];
        assert_eq!(
            (card.props()["role"].as_str(), card.props()["tone"].as_str()),
            (Some("agent.request"), Some("warning"))
        );
        assert_eq!(card.child_nodes()[0].props()["text"], "mounts: a, b");
        let first = &card.child_nodes()[1].child_nodes()[0];
        assert_eq!(first.child_nodes()[0].props()["text"], "Replace");
        assert_eq!(first.child_nodes()[0].props()["variant"], "primary");
        assert_eq!(first.child_nodes()[1].props()["spans"][0]["t"], "make it match");
        assert!(find(region(&v, 1), "omp.working").is_none());
    }

    #[test]
    fn the_sandbox_names_the_sign_in() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        let mut info = info();
        let api = |t: &Transcript, info: &Info| sandbox_rows(t, info)[1].1.clone();
        assert_eq!(api(&t, &info), "API");
        // Reported quotas identify a subscription login.
        let meta = json!({"_claude/rateLimit": {"rateLimitType": "five_hour", "utilization": 0.8}});
        t.apply(&json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "_meta": meta}), Instant::now());
        assert_eq!(api(&t, &info), "Subscription");
        info.vertex = true;
        assert_eq!(api(&t, &info), "API (Vertex)");
    }

    #[test]
    fn host_tools_draw_as_commands_named_for_the_tool() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Idle;
        t.prompt(&super::super::model::Prompt::text("test it on the host"), now);
        let ran =
            "Ran `cargo test` in /w on the user's computer (id \"run-1\"), exited with status 101.\nerror: 1 failed";
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "name": "mcp__sand__host_run",
                "title": "sand: host_run", "kind": "other", "status": "completed",
                "rawInput": {"command": "cargo test", "reason": "Run the tests on the host."},
                "content": [{"type": "content", "content": {"type": "text", "text": ran}}]}),
            now,
        );
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "title": "sand-acp: host_capture", "kind": "other",
                "status": "completed", "rawInput": {"id": "run-1", "reason": "Read the test log."},
                "content": [{"type": "content", "content": {"type": "text", "text": "[run-1: exited with status 0]\nok"}}]}),
            now,
        );
        let v = view(&t, &Composer::default(), &info());
        let main = region(&v, 0);
        let run_tool = &main[1];
        // The head names the tool and reads its reason; the command and output are the body's.
        assert_eq!(
            (
                run_tool.props()["title"].as_str(),
                run_tool.props()["target"].as_str(),
                run_tool.props()["frame"].as_str()
            ),
            (Some("Host run"), Some("Run the tests on the host."), Some("inline"))
        );
        assert_eq!(run_tool.props()["command"], "cargo test");
        let run = &run_tool.child_nodes()[0];
        assert_eq!(run.child_nodes()[0].props()["text"], "cargo test");
        assert_eq!(run.child_nodes()[1].props()["text"], "error: 1 failed", "without what sand tells the agent");
        let foot = find(run.child_nodes(), "omp.run.foot").expect("the run's foot");
        assert_eq!(
            (foot.child_nodes()[0].props()["text"].as_str(), foot.child_nodes()[0].props()["tone"].as_str()),
            (Some("Exit 101"), Some("error"))
        );
        let capture = &main[2];
        assert_eq!(
            (capture.props()["title"].as_str(), capture.props()["target"].as_str(), capture.props()["frame"].as_str()),
            (Some("Host capture"), Some("Read the test log."), Some("inline"))
        );
        let output = &capture.child_nodes()[0];
        assert_eq!((output.kind(), output.props()["text"].as_str()), ("ansi", Some("ok")));
    }

    #[test]
    fn a_turn_is_grouped_with_its_tools_and_usage() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Idle;
        t.prompt(&super::super::model::Prompt::text("fix it"), now);
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "`cargo test`", "kind": "execute",
                "status": "completed", "rawInput": {"command": "cargo test"},
                "content": [{"type": "content", "content": {"type": "text", "text": "```\nok\n```"}}]}),
            now,
        );
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t2", "kind": "edit", "status": "completed",
                "locations": [{"path": "/w/a.rs"}],
                "content": [{"type": "diff", "path": "/w/a.rs", "oldText": "a\nb", "newText": "a\nc\nd"}]}),
            now,
        );
        t.apply(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}), now);
        t.apply(
            &json!({"sessionUpdate": "usage_update", "used": 80000, "size": 200000, "cost": {"amount": 0.04}}),
            now,
        );
        t.turn_ended(Some("end_turn"), &json!({"totalTokens": 18000}), now + Duration::from_secs(8));
        let v = view(&t, &Composer::default(), &info());
        let main = region(&v, 0);
        assert_eq!(
            (main[0].props()["role"].as_str(), main[0].props()["tone"].as_str()),
            (Some("omp.user"), Some("user"))
        );
        // As omp: tools are blocks of their own, between replies.
        let kinds: Vec<&str> = main[1..4].iter().map(Node::kind).collect();
        assert_eq!(kinds, ["tool", "tool", "col"]);
        let bash = &main[1];
        assert_eq!((bash.props()["title"].as_str(), bash.props()["frame"].as_str()), (Some("Bash"), Some("inline")));
        assert_eq!(
            (bash.props()["command"].as_str(), bash.props()["preview"].as_str()),
            (Some("cargo test"), Some("children"))
        );
        let run = &bash.child_nodes()[0];
        assert_eq!(run.props()["role"], "omp.run");
        // The head reads what the command does, and the command leads its body.
        assert_eq!(bash.props()["target"], "Run the tests");
        assert_eq!(run.child_nodes()[0].props()["text"], "cargo test");
        assert_eq!(run.child_nodes()[1].props()["text"], "ok");
        let foot = find(run.child_nodes(), "omp.run.foot").expect("the run's foot");
        assert_eq!(foot.child_nodes()[0].props()["text"], "Done");
        let edit = &main[2];
        assert_eq!(edit.props()["frame"], "card");
        assert_eq!(edit.props()["meta"], json!(["+2 −1"]));
        assert_eq!(edit.props()["collapsed"], true, "an edit folds once written");
        assert_eq!(bash.props()["intent"], "Run the tests", "a folded run's line reads the description");
        let reply = &main[3];
        assert_eq!(reply.props()["role"], "omp.assistant");
        let usage = find(reply.child_nodes(), "omp.turn.usage").expect("the usage closes the reply");
        assert_eq!(usage.child_nodes()[0].props()["spans"][0]["t"], "8.0s · 18k tok · $0.04 this turn");
        assert_eq!(usage.props()["title"], "This turn: 8.0s · 18,000 tokens · $0.04");

        let dock = region(&v, 1);
        let composer = find(dock, "sand.composer").unwrap();
        let context = find(composer.child_nodes(), "omp.composer.context").expect("a context bar on the composer");
        assert_eq!(context.props()["value"], 0.4);
        assert_eq!((&context.props()["label"], &context.props()["total"]), (&json!("40%"), &json!("200k")));
        assert!(context.props().get("marks").is_none(), "where it compacts is not known yet");
        // One row, as omp's: the chips, where it runs, then at the right the bell, the cost and send.
        assert!(find(dock, "sand.composer.facts").is_none());
        let bar = find(dock, "sand.composer.bar").unwrap();
        let roles: Vec<&str> =
            bar.child_nodes().iter().map(|n| n.props().get("role").and_then(|r| r.as_str()).unwrap_or("")).collect();
        let at = roles.iter().position(|r| *r == "sand.composer.access").unwrap();
        assert_eq!(roles[..at], ["sand.composer.model"], "the model's pill, then the shield");
        assert_eq!(
            roles[at + 1..],
            [
                "sand.composer.fact",
                "sand.composer.branch",
                "sand.composer.where",
                "sand.composer.settings",
                "sand.notices",
                "sand.composer.usage",
                "sand.composer.send"
            ],
            "started elsewhere: sand's own directory and branch, then the sandbox"
        );
        assert_eq!(bar.props()["hostChips"], json!([]), "Tern's chips would name the pane's directory");
        let at = |role: &str| find(bar.child_nodes(), role).unwrap();
        let extras: Vec<&str> =
            at("sand.composer.where").child_nodes().iter().map(|n| n.props()["role"].as_str().unwrap()).collect();
        assert_eq!(extras, ["sand.composer.sandbox"], "after Tern's chips, as omp's extras");
        assert_eq!(at("sand.composer.where").props()["composerPart"], "extras");
        assert_eq!(at("sand.composer.fact").child_nodes()[1].props()["text"], "~/src/app");
        let branch = at("sand.composer.branch");
        assert_eq!(branch.child_nodes()[1].props()["text"], "main");
        assert!(branch.child_nodes()[1].props().get("tone").is_none(), "the branch is neutral, as omp's");
        // The sandbox: its icon alone, and in its panel its name, the API and the MCP servers.
        let sandbox = at("sand.composer.sandbox").props();
        assert_eq!((sandbox["icon"].as_str(), sandbox["text"].as_str()), (Some("box"), Some("")));
        assert_eq!(sandbox["tone"], "warning", "github waits for its sign-in");
        let rows = sandbox_rows(&t, &info());
        let rows: Vec<(&str, &str)> = rows.iter().map(|(_, label, detail)| (label.as_str(), detail.as_str())).collect();
        assert_eq!(
            rows,
            [
                ("claude-app", "running"),
                ("API", "reachable · api.anthropic.com"),
                ("github", "needs authorization: sbx mcp auth github"),
                ("sand", "connected"),
            ]
        );
        let usage = find(dock, "sand.composer.usage").unwrap().props();
        assert_eq!(usage["spans"][0]["t"], "$0.04");
        assert_eq!(usage["spend"], json!({"paid": 0.04, "subscription": 0.0}), "no limits: the API pays");
        assert_eq!(usage["composerPart"], "usage");
    }

    #[test]
    fn the_composer_always_shows_its_box_and_the_model_with_its_effort() {
        let mut t = Transcript::default();
        // While setting up, a spinner stands for both until the agent says.
        let v = view(&t, &Composer::default(), &info());
        let loading = find(region(&v, 1), "sand.composer.loading").expect("a spinner");
        assert_eq!(loading.child_nodes()[0].kind(), "spinner");
        assert!(find(region(&v, 1), "sand.composer.model").is_none());
        assert!(find(region(&v, 1), "sand.composer.effort").is_none());
        // An agent that never says leaves the host's settings to name them; nothing can be changed.
        t.turn = Turn::Idle;
        let v = view(&t, &Composer::default(), &info());
        assert!(find(region(&v, 1), "sand.composer.loading").is_none());
        let composer = find(region(&v, 1), "sand.composer").unwrap();
        assert_eq!(composer.child_nodes()[0].props()["min"], json!({"h": "1lines"}));
        // One pill, as omp's: Tern's effort ring, filled to its level, then the model.
        let pill = find(region(&v, 1), "sand.composer.model").unwrap();
        let roles: Vec<&str> = pill.child_nodes().iter().map(|n| n.props()["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["sand.composer.effort", "sand.composer.model.pick"]);
        let effort = &pill.child_nodes()[0];
        assert_eq!(
            (effort.child_nodes()[0].kind(), effort.child_nodes()[0].props()["level"].as_str()),
            ("effort", Some("high"))
        );
        assert_eq!(pill.child_nodes()[1].child_nodes()[1].props()["text"], "opus");
        // Tern's composer by its parts: kept open, without Tern's own chips; the effort is the model's own.
        let part = |role: &str| find(region(&v, 1), role).unwrap().props()["composerPart"].clone();
        assert_eq!(part("sand.composer"), "composer");
        assert_eq!(composer.props()["foldUnfocused"], false);
        assert_eq!(part("sand.composer.bar"), "bar");
        assert_eq!(find(region(&v, 1), "sand.composer.bar").unwrap().props()["hostChips"], json!([]));
        assert_eq!((part("sand.composer.model"), part("sand.composer.effort")), (json!("model"), json!("effort")));

        t.turn = Turn::Exited;
        t.set_options(&json!([
            {"id": "model", "category": "model", "currentValue": "sonnet",
             "options": [{"value": "sonnet", "name": "Sonnet 5.5"}, {"value": "opus", "name": "Opus 5.5"}]},
            {"id": "effort", "category": "thought_level", "currentValue": "low",
             "options": [{"value": "low", "name": "low"}, {"value": "max", "name": "max"}]}]));
        let v = view(&t, &Composer::default(), &info());
        let trigger = find(region(&v, 1), "sand.composer.model.pick").unwrap();
        assert_eq!(trigger.child_nodes()[1].props()["text"], "Sonnet 5.5");
        assert!(find(region(&v, 2), "sand.models").is_none());
        // The effort is Tern's ring alone; with levels to pick, a click opens their panel.
        let effort = find(region(&v, 1), "sand.composer.effort").unwrap();
        assert_eq!(effort.child_nodes().len(), 1);
        assert_eq!(effort.child_nodes()[0].props()["level"], "low");
        assert!(find(region(&v, 1), "sand.composer.effort.pick").is_none(), "no select of its own");
        let composer = find(region(&v, 1), "sand.composer").unwrap();
        assert!(composer.child_nodes()[0].props().get("readonly").is_none());
    }

    #[test]
    fn model_picker_checks_the_current_model_independently_of_search_and_highlight() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.set_models(&json!({"currentModelId":"sonnet", "availableModels":[
            {"modelId":"sonnet","name":"Sonnet","description":"Everyday work"}]}));
        t.set_options(&json!([
            {"id":"model","currentValue":"sonnet","options":[{"group":"Models","options":[
                {"value":"sonnet","name":"Sonnet"},
                {"value":"gpt","name":"GPT","description":"Complex coding"}]}]},
            {"id":"effort","currentValue":"medium","options":[
                {"value":"low"},{"value":"medium"},{"value":"high"}]}]));
        t.model_menu = Some(super::super::model::ModelMenu {
            query: String::new(),
            active: 0,
            tab: Tab::Provider("provider:openai".into()),
        });
        let v = view(&t, &Composer::default(), &info());
        let panel = region(&v, 2);
        assert_eq!(panel[0].props()["anchor"], json!({"node":"dock.composer.bar.model","side":"above"}));
        let list = find(panel, "sand.models.list").unwrap();
        assert_eq!(list.props()["selected"], "layer.models.frame.body.list.m0");
        // The tab's models alone, though the model in use is another provider's.
        let rows = list.child_nodes();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].props().get("value").is_none());
        assert_eq!(rows[0].props()["icon"], "provider:openai");
        assert_eq!(rows[0].props()["detail"], "Complex coding");
        let tabs = find(panel, "sand.models.tabs").unwrap().child_nodes();
        let shown: Vec<_> = tabs
            .iter()
            .map(|tab| (tab.child_nodes()[0].props()["name"].as_str().unwrap(), tab.props().get("tone").is_some()))
            .collect();
        assert_eq!(shown, [("star", false), ("provider:anthropic", false), ("provider:openai", true)]);

        t.model_menu.as_mut().unwrap().tab = Tab::Provider("provider:anthropic".into());
        t.preferences.default = t.as_default("claude");
        let v = view(&t, &Composer::default(), &info());
        let panel = region(&v, 2);
        let rows = find(panel, "sand.models.list").unwrap().child_nodes();
        assert_eq!(rows[0].props()["icon"], "provider:anthropic");
        assert_eq!(rows[0].props()["detail"], "Everyday work");
        let value = rows[0].props()["value"].to_string();
        assert!(value.contains('✓') && value.contains("Default"));
        let default = find(panel, "sand.models.default").unwrap().child_nodes();
        assert_eq!(default[0].props()["text"], "Default: Sonnet · medium");
        let slider = find(panel, "sand.models.slider").unwrap().props();
        assert_eq!((slider["value"].as_f64(), slider["max"].as_f64()), (Some(1.0), Some(2.0)));
        t.model_menu.as_mut().unwrap().query = "gpt".into();
        let filtered = view(&t, &Composer::default(), &info());
        let rows = find(region(&filtered, 2), "sand.models.list").unwrap().child_nodes();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].props()["label"], "GPT");
        t.set_options(&json!([]));
        let v = view(&t, &Composer::default(), &info());
        let panel = region(&v, 2);
        assert!(find(panel, "sand.models.slider").is_none());
        assert!(find(panel, "sand.models.list").unwrap().child_nodes().is_empty());
    }

    #[test]
    fn the_efforts_panel_leads_each_level_with_its_ring() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.set_options(&json!([
            {"id": "effort", "category": "thought_level", "currentValue": "medium",
             "options": [{"value": "default", "name": "Default"}, {"value": "low", "name": "Low"},
                         {"value": "medium", "name": "Medium"}, {"value": "xhigh", "name": "Xhigh"},
                         {"value": "max", "name": "Max"}]}]));
        let v = view(&t, &Composer::default(), &info());
        assert!(region(&v, 2).iter().all(|n| n.props()["role"] != "sand.effort"), "closed at first");

        t.effort_menu = true;
        let v = view(&t, &Composer::default(), &info());
        let panel = &region(&v, 2)[0];
        assert_eq!(panel.props()["role"], "sand.effort");
        assert_eq!(panel.props()["anchor"], json!({"node": EFFORT, "side": "above"}));
        assert_eq!(panel.props()["actions"]["outside"], "close");
        let rows = find(panel.child_nodes(), "sand.effort.levels").unwrap().child_nodes();
        let shown: Vec<(&str, &str, bool)> = rows
            .iter()
            .map(|r| {
                let c = r.child_nodes();
                assert_eq!(c[0].kind(), "effort");
                (
                    c[0].props()["level"].as_str().unwrap(),
                    c[1].props()["text"].as_str().unwrap(),
                    r.props().get("tone").is_some(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("auto", "Default", false),
                ("low", "Low", false),
                ("medium", "Medium", true),
                ("xhigh", "Xhigh", false),
                ("max", "Max", false)
            ]
        );
        // The ring in the pill says it is open.
        assert_eq!(find(region(&v, 1), "sand.composer.effort").unwrap().props()["tone"], "accent");
        assert_eq!(effort_level("Extra High"), "xhigh");
    }

    #[test]
    fn one_shield_picks_the_agents_permissions_and_host_access_side_by_side() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.modes = vec![
            super::super::model::Choice { description: None, id: "default".into(), name: "Default".into() },
            super::super::model::Choice {
                description: None,
                id: "bypassPermissions".into(),
                name: "Bypass Permissions".into(),
            },
        ];
        t.mode = Some("default".into());
        let shield = |t: &Transcript| {
            find(region(&view(t, &Composer::default(), &info()), 1), "sand.composer.access").unwrap().props().clone()
        };
        let shown = shield(&t);
        assert_eq!((shown["icon"].as_str(), shown.get("tone")), (Some("shield"), None), "nothing asks less: plain");
        assert_eq!(shown["text"], "", "just the shield");
        assert!(
            find(region(&view(&t, &Composer::default(), &info()), 1), "sand.auto").is_none(),
            "no toggle of its own"
        );

        // Open, a panel over it: the modes at the left, host access at the right, a dot at each one in force.
        t.access = true;
        let v = view(&t, &Composer::default(), &info());
        let panel = &region(&v, 2)[0];
        assert_eq!(panel.props()["role"], "sand.access");
        assert_eq!(panel.props()["anchor"], json!({"node": ACCESS, "side": "above"}));
        assert_eq!(panel.props()["actions"]["outside"], "close");
        let columns = find(panel.child_nodes(), "sand.access.columns").unwrap().child_nodes();
        let column = |c: &Node<Msg>| -> Vec<(String, bool)> {
            c.child_nodes()[1..]
                .iter()
                .map(|r| {
                    (r.child_nodes()[1].props()["text"].as_str().unwrap().to_string(), r.props().get("tone").is_some())
                })
                .collect()
        };
        assert_eq!(columns[0].child_nodes()[0].props()["text"], "Agent permissions");
        assert_eq!(column(&columns[0]), [("Default".to_string(), true), ("Bypass Permissions".into(), false)]);
        assert_eq!(columns[1].child_nodes()[0].props()["text"], "Host access");
        assert_eq!(
            column(&columns[1]),
            [
                ("Ask first".to_string(), true),
                ("Approve without asking".into(), false),
                ("Approve, commands in a pane".into(), false)
            ]
        );
        assert_eq!(columns[1].child_nodes()[2].props()["title"], "commands run in the background");

        // Either asking less turns the shield amber.
        t.mode = Some("bypassPermissions".into());
        let shown = shield(&t);
        assert_eq!((shown["icon"].as_str(), shown["tone"].as_str()), (Some("shield-alert"), Some("warning")));
        t.mode = Some("default".into());
        (t.auto_approve, t.auto_in_pane) = (true, true);
        assert_eq!(shield(&t)["tone"], "warning");
        let v = view(&t, &Composer::default(), &info());
        let columns = find(region(&v, 2)[0].child_nodes(), "sand.access.columns").unwrap().child_nodes();
        assert!(columns[1].child_nodes()[3].props().get("tone").is_some(), "in a pane, in force");
    }

    #[test]
    fn only_the_current_providers_tool_can_ask_when_ids_repeat() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        let params = |title: &str| {
            json!({"toolCall": {"toolCallId": "same", "title": title, "kind": "other"},
            "options": [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]})
        };
        t.ask(json!(1), &params("Old tool"), now);
        t.answer(Approval::Denied);
        t.reset_provider();
        t.ask(json!(1), &params("Current tool"), now);
        let v = view(&t, &Composer::default(), &info());
        let tools: Vec<_> = region(&v, 0).iter().filter(|n| n.kind() == "tool").collect();
        assert_eq!(tools.len(), 2);
        assert_ne!(tools[0].props()["status"], "ask");
        assert_eq!(tools[1].props()["status"], "ask");
        assert_eq!(tools[1].props()["title"], "Current tool");
    }

    #[test]
    fn a_tool_waiting_for_permission_asks_with_the_agents_labels() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Working;
        let params = json!({"toolCall": {"toolCallId": "t1", "title": "Write a.rs", "kind": "edit",
                "locations": [{"path": "/w/a.rs"}]},
            "options": [{"optionId": "y", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "n", "name": "Reject", "kind": "reject_once"}]});
        t.ask(json!(1), &params, now);
        let v = view(&t, &Composer::default(), &info());
        let tool = &region(&v, 0)[0];
        assert_eq!((tool.props()["status"].as_str(), tool.props()["frame"].as_str()), (Some("ask"), Some("card")));
        assert_eq!(tool.props()["ask"]["always"], false, "no button that nothing answers");
        let dock = region(&v, 1);
        assert!(find(dock, "omp.working").is_none());
        let composer = find(dock, "sand.composer").unwrap();
        // As omp: the approval sits over the editor, a choice per option of the agent's.
        let approval = &composer.child_nodes()[0];
        assert_eq!(approval.props()["role"], "sand.approval");
        let choices = find(approval.child_nodes(), "omp.approval.choices").unwrap();
        let labels: Vec<&str> = choices.child_nodes().iter().map(|i| i.props()["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Allow", "Reject"]);
        assert_eq!(choices.child_nodes()[1].props()["tone"], "error");
        let serial = t.permission.as_ref().unwrap().serial;
        assert_eq!(choices.props()["selected"], format!("dock.composer.approval{serial}.choices.o0"));
        let editor = composer.child_nodes().iter().find(|n| n.kind() == "editor").unwrap();
        assert_eq!(editor.props()["placeholder"], "Enter allows · Esc denies");

        // ↓ then Enter picks Reject.
        t.permission.as_mut().unwrap().selected = 1;
        let v = view(&t, &Composer::default(), &info());
        let choices = find(region(&v, 1), "omp.approval.choices").unwrap();
        assert_eq!(choices.props()["selected"], format!("dock.composer.approval{serial}.choices.o1"));
        assert_eq!(t.answer_option(1), Some((json!(1), Some("n".to_string()))));
        assert!(t.permission.is_none());
    }

    #[test]
    fn reads_in_a_row_share_a_line_and_thoughts_fold_once_done() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Working;
        t.prompt(&super::super::model::Prompt::text("look"), now);
        t.apply(&json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}}), now);
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(region(&v, 0)[0].props()["chatPart"], "prompt");
        assert_eq!(region(&v, 0)[1].props()["chatPart"], "reply");
        assert_eq!(find(region(&v, 1), "omp.working").unwrap().props()["chatPart"], "working");
        let thought = &region(&v, 0)[1].child_nodes()[0];
        assert_eq!(thought.props()["chatPart"], "thought");
        assert_eq!(thought.props()["live"], true);
        assert_eq!(
            (thought.props()["role"].as_str(), thought.props()["collapsed"].as_bool()),
            (Some("omp.thinking.live"), Some(false))
        );
        for (id, path) in [("r1", "/w/src/a.rs"), ("r2", "/w/src/b.rs")] {
            t.apply(
                &json!({"sessionUpdate": "tool_call", "toolCallId": id, "kind": "read", "status": "completed",
                    "locations": [{"path": path}]}),
                now,
            );
        }
        let v = view(&t, &Composer::default(), &info());
        let main = region(&v, 0);
        let thought = &main[1].child_nodes()[0];
        assert_eq!(thought.props()["chatPart"], "thought");
        assert_eq!(thought.props()["live"], false);
        assert_eq!(
            (thought.props()["role"].as_str(), thought.props()["collapsed"].as_bool()),
            (Some("omp.thinking"), Some(true))
        );
        let group = &main[2];
        assert_eq!((group.kind(), group.props()["target"].as_str()), ("tool", Some("2 files")));
        assert_eq!(group.props()["frame"], "inline");
        assert_eq!(group.child_nodes().len(), 2);
        assert_eq!(group.child_nodes()[1].child_nodes()[1].props()["spans"][1]["t"], "b.rs");
        // A fold the person makes stays.
        t.folds.insert("e1".into(), false);
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(region(&v, 0)[1].child_nodes()[0].props()["collapsed"], false);
    }

    #[test]
    fn a_stopped_reply_is_marked_interrupted_with_or_without_text() {
        let now = Instant::now();
        for text in [true, false] {
            for (reason, stopped) in [("cancelled", true), ("end_turn", false)] {
                let mut t = Transcript::default();
                t.prompt(&super::super::model::Prompt::text("go"), now);
                if text {
                    let chunk =
                        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "a"}});
                    t.apply(&chunk, now);
                }
                t.turn_ended(Some(reason), &json!({}), now);
                let v = view(&t, &Composer::default(), &info());
                let reply = find(region(&v, 0), "omp.assistant").unwrap();
                assert_eq!(reply.props()["chatPart"], "reply");
                assert_eq!(reply.props().get("interrupted").is_some_and(|v| v == true), stopped, "{reason}");
            }
        }
    }

    #[test]
    fn tern_recognises_sands_queue_and_notices_as_chat_parts() {
        let mut t = Transcript::default();
        t.turn = Turn::Working;
        t.entries.push(Entry::Notice("Cancelled".into()));
        t.queue.push(super::super::model::Prompt::text("try again"));
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(find(region(&v, 0), "omp.notice.warning").unwrap().props()["chatPart"], "notice");
        assert_eq!(find(region(&v, 1), "sand.queue").unwrap().props()["chatPart"], "queue");
    }

    #[test]
    fn slash_commands_complete_under_the_caret_and_sessions_pick() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.commands = vec![commands::SlashCommand {
            name: "review".into(),
            description: "Review a PR\nor a branch".into(),
            hint: Some("PR number".into()),
            builtin: false,
        }];
        let mut composer = Composer::default();
        composer.insert("/re");
        composer.pick = 1;
        let v = view(&t, &composer, &info());
        let overlay = &region(&v, 2)[0];
        assert_eq!(overlay.props()["role"], "omp.autocomplete");
        assert_eq!(overlay.props()["anchor"], json!({"caret": EDITOR}));
        let list = &overlay.child_nodes()[0];
        assert_eq!(list.props()["selected"], "layer.complete.list.c1");
        let labels: Vec<String> = list
            .child_nodes()
            .iter()
            .map(|i| i.props()["label"].as_array().unwrap().iter().map(|s| s["t"].as_str().unwrap()).collect())
            .collect();
        assert_eq!(labels, ["/resume", "/review"]);
        // What was typed is marked, as omp's popup marks it.
        assert_eq!(list.child_nodes()[1].props()["label"][0], json!({"t": "/re", "s": "mark"}));
        assert_eq!(list.child_nodes()[1].props()["detail"], "Review a PR or a branch");
        assert_eq!(list.child_nodes()[1].props()["title"], "Review a PR\nor a branch");
        assert_eq!(list.child_nodes()[1].props()["value"], "PR number");
        composer.dismissed = true;
        assert!(region(&view(&t, &composer, &info()), 2).is_empty());

        let entry = |id: &str, title: &str, cwd: &str, updated: &str| super::super::model::SessionEntry {
            id: id.into(),
            title: Some(title.into()),
            cwd: Some(cwd.into()),
            updated: Some(updated.into()),
            ..Default::default()
        };
        t.picker = Some(SessionPicker {
            sessions: vec![
                entry("abcdef123456", "Fix the build", "/w", "2026-11-02T11:04:00Z"),
                entry("fedcba654321", "Write the docs", "/w", "2026-11-02T00:00:00Z"),
            ],
            current: Some("fedcba654321".into()),
            listed_at: Some(1_793_620_800), // 2026-11-02T12:00:00Z
            query: "build".into(),
            ..SessionPicker::default()
        });
        let v = view(&t, &Composer::default(), &info());
        let picker = &region(&v, 2)[0];
        assert_eq!(picker.kind(), "picker");
        let props = picker.props();
        assert_eq!(props["role"], "sand.sessions");
        assert_eq!(props["query"], "build");
        assert_eq!(props["cursor"], 5);
        assert_eq!(props["total"], 2);
        assert_eq!(props["items"][0]["label"], "Fix the build");
        assert_eq!(props["items"][0]["facts"], json!({"updated": "56m"}));
        assert_eq!(props["items"][1]["facts"], json!({"updated": "12h"}));
        // The search narrows the order, marks the match and keeps a row highlighted.
        assert_eq!(props["order"], json!(["abcdef123456"]));
        assert_eq!(props["hits"], json!({"abcdef123456": [[8, 13]]}));
        assert_eq!(props["selected"], "abcdef123456");
        assert_eq!(props["current"], json!(["fedcba654321"]));
        // One directory: no column for it.
        assert_eq!(props["columns"].as_array().unwrap().len(), 1);
        let actions: Vec<&str> =
            props["actions"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
        assert_eq!(actions, ["close", "resume"]);

        t.picker.as_mut().unwrap().query = "nothing".into();
        let v = view(&t, &Composer::default(), &info());
        let props = region(&v, 2)[0].props().clone();
        assert_eq!(props["order"], json!([]));
        assert_eq!(props["empty"], "No sessions match “nothing”");
        assert_eq!(props["actions"][1]["disabled"], true, "nothing to resume");

        // Each session leads with its last model's logo; another harness's says whose
        // it is, and resumes in its own harness or switches to this one.
        let mut theirs = entry("0199aaaa", "Fix the login", "/w", "2026-11-02T11:30:00Z");
        theirs.harness = Some("codex".into());
        theirs.model = Some("astra".into());
        let mut mine = entry("abcdef123456", "Fix the build", "/w", "2026-11-02T11:04:00Z");
        mine.model = Some("claude-opus-5-5".into());
        let plain = entry("fedcba654321", "Write the docs", "/w", "2026-11-02T00:00:00Z");
        t.picker = Some(SessionPicker { sessions: vec![theirs, mine, plain], ..SessionPicker::default() });
        let v = view(&t, &Composer::default(), &info());
        let props = region(&v, 2)[0].props().clone();
        let items = props["items"].as_array().unwrap();
        assert_eq!(items[0]["icon"], "provider:openai");
        assert!(items[0].get("badges").is_none());
        assert_eq!(items[0]["facts"]["model"], "astra");
        assert_eq!(items[1]["icon"], "provider:anthropic");
        assert!(items[1].get("badges").is_none());
        assert_eq!(items[2]["icon"], "provider:anthropic", "no model known: its harness's maker");
        assert!(props["columns"].as_array().unwrap().iter().any(|c| c["id"] == "model"));
        let labels: Vec<(&str, &str)> = props["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["id"].as_str().unwrap(), a["label"].as_str().unwrap()))
            .collect();
        assert_eq!(labels, [("close", "Close"), ("switch", "Switch to Claude Code"), ("resume", "Resume")]);
        t.picker.as_mut().unwrap().selected = 1;
        let v = view(&t, &Composer::default(), &info());
        let ids: Vec<String> = region(&v, 2)[0].props()["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["close", "resume"], "this harness's own session resumes");

        let picker = t.picker.as_mut().unwrap();
        picker.sessions[1].sandbox = Some("claude-demo".into());
        picker.sessions[1].branch = Some("feature/a".into());
        picker.sessions[1].reopen = Some("claude:one".into());
        let props = session_picker(picker, &info()).props().clone();
        assert_eq!(props["items"][1]["facts"]["sandbox"], "claude-demo");
        assert_eq!(props["items"][1]["facts"]["branch"], "feature/a");
        assert_eq!(props["actions"][1]["id"], "split");
        picker.all = true;
        let props = session_picker(picker, &info()).props().clone();
        assert_eq!(props["actions"].as_array().unwrap().len(), 2);
        assert_eq!(props["actions"][1]["id"], "split");
        assert_eq!(props["actions"][1]["keys"], json!(["enter"]));

        t.picker = Some(SessionPicker { loading: true, ..SessionPicker::default() });
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(region(&v, 2)[0].props()["state"], "loading");
    }

    #[test]
    fn alerts_sit_above_the_composer_with_the_other_notifications() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.hidden = true;
        t.note("Finished", "success");
        let mut composer = Composer::default();
        composer.refuse("Usage limit exceeded", "error");
        let v = view(&t, &composer, &info());
        let dock = region(&v, 1);
        let roles: Vec<_> = dock.iter().filter_map(|n| n.props()["role"].as_str()).collect();
        assert_eq!(roles, ["sand.notes", "sand.composer.alert", "sand.composer"]);
        let alert = find(dock, "sand.composer.alert").unwrap();
        assert_eq!(alert.props()["tone"], "error");
        assert_eq!(alert.child_nodes()[1].props()["text"], "Usage limit exceeded");
    }

    #[test]
    fn the_composer_shows_the_rest_of_a_command_and_whats_waiting() {
        let mut t = Transcript::default();
        t.turn = Turn::Working;
        let mut composer = Composer::default();
        composer.insert("/ses");
        let v = view(&t, &composer, &info());
        let composer_node = find(region(&v, 1), "sand.composer").unwrap();
        let editor = composer_node.child_nodes().iter().find(|n| n.kind() == "editor").unwrap();
        assert_eq!(editor.props()["ghost"], "sions");
        assert!(find(region(&v, 1), "omp.working.stop").is_some(), "the working line stops the turn");

        t.queue = vec![
            super::super::model::Prompt::text("then the docs"),
            super::super::model::Prompt::text("and the changelog"),
        ];
        t.queue_paused = true;
        t.hidden = true;
        t.note("Claude Code finished", "success");
        let v = view(&t, &Composer::default(), &info());
        let dock = region(&v, 1);
        let notes = find(dock, "sand.notes").expect("notes");
        assert_eq!(notes.child_nodes()[0].child_nodes()[0].child_nodes()[1].props()["text"], "Claude Code finished");
        let queue = find(dock, "sand.queue").expect("the queue");
        assert_eq!(queue.child_nodes().len(), 3, "two follow-ups and the paused choice");
        assert_eq!(queue.child_nodes()[0].props()["role"], "omp.queue.item");
        assert_eq!(queue.child_nodes()[0].child_nodes()[1].props()["text"], "then the docs");
        assert_eq!(find(queue.child_nodes(), "omp.queue.count").unwrap().props()["text"], "2 queued");
        // What waits sits right over the composer.
        let roles: Vec<&str> = dock.iter().filter_map(|n| n.props()["role"].as_str()).collect();
        assert_eq!(roles[roles.len() - 2..], ["sand.queue", "sand.composer"]);
        assert_eq!(queue.child_nodes()[2].child_nodes()[1].props()["text"], "Continue queue");
    }

    #[test]
    fn the_welcome_offers_the_last_session_and_the_others() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        t.last_session = Some(super::super::model::SessionEntry {
            id: "S9".into(),
            title: Some("Fix the build".into()),
            model: Some("gpt-6".into()),
            ..Default::default()
        });
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(find(region(&v, 0), "omp.welcome").unwrap().props()["chatPart"], "welcome");
        let starters = find(v.regions()[0].unwrap().child_nodes(), "agent.starters").unwrap();
        let buttons = starters.child_nodes();
        let labels: Vec<&str> = buttons.iter().map(|b| b.props()["text"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Continue “Fix the build”", "All sessions"]);
        assert_eq!(buttons[0].props()["icon"], "provider:openai");

        t.last_session = None;
        let v = view(&t, &Composer::default(), &info());
        assert!(find(v.regions()[0].unwrap().child_nodes(), "agent.starters").is_none());
    }

    #[test]
    fn network_and_mount_questions_show_as_cards() {
        let mut t = Transcript::default();
        t.turn = Turn::Working;
        t.confirms =
            vec!["Sandbox 'claude-app' asks to mount a directory of this computer:\n\n/src/lib\n\nMount it?".into()];
        t.network = vec![crate::network::Approval {
            id: "a1".into(),
            host: "api.github.com".into(),
            options: vec![
                crate::network::Choice { id: "deny".into(), label: "Deny".into() },
                crate::network::Choice { id: "once".into(), label: "Allow once".into() },
            ],
        }];
        let v = view(&t, &Composer::default(), &info());
        let dock = region(&v, 1);
        let (mount, network) = (&dock[0], &dock[1]);
        assert_eq!(mount.props()["head"], "Sandbox 'claude-app' asks to mount a directory of this computer:");
        assert_eq!(mount.props()["icon"], "folder-plus");
        assert_eq!(mount.child_nodes()[0].props()["text"], "/src/lib");
        assert_eq!(mount.child_nodes()[1].props()["text"], "Mount it?");
        assert_eq!(network.props()["head"], "Network access to api.github.com");
        let answers = &network.child_nodes()[1].child_nodes();
        assert_eq!(
            (answers[0].props()["variant"].as_str(), answers[1].props()["variant"].as_str()),
            (Some("quiet"), Some("primary"))
        );
    }

    #[test]
    fn a_command_question_shows_the_command_as_code_and_the_rest_as_plain_text() {
        let mut t = Transcript::default();
        t.turn = Turn::Working;
        t.confirms = vec![
            "Sandbox 'x' asks to run a command on this computer:\n\n$ for f in $(ls *.jsonl); do echo $f; done\n\n\
             in /tmp, in the background.\n\nThe agent says: \u{201c}a *b* $c$\u{201d}\n\nRun it?"
                .into(),
        ];
        let v = view(&t, &Composer::default(), &info());
        let card = &region(&v, 1)[0];
        let body = card.child_nodes();
        assert_eq!(body[0].props()["text"], "for f in $(ls *.jsonl); do echo $f; done");
        assert_eq!(body[0].props()["lang"], "bash");
        assert_eq!(body[1].props()["text"], "in /tmp, in the background.");
        assert_eq!(body[2].props()["spans"][1]["t"], "\u{201c}a *b* $c$\u{201d}");
        assert_eq!(body[3].props()["text"], "Run it?");
    }

    #[test]
    fn a_newer_image_is_offered_in_a_card_and_shown_in_the_notifications() {
        let mut t = Transcript::default();
        t.turn = Turn::Working;
        t.confirms = vec![super::super::Confirm::new(
            "A newer nightly image is available for sandbox 'claude-app'\n\nDownload it?",
            "Download",
            "Skip this build",
        )];
        let mut info = info();
        info.image = Some(crate::update::Status { text: "new image 31%".into(), ready: false });
        let v = view(&t, &Composer::default(), &info);
        let card = &region(&v, 1)[0];
        assert_eq!((card.props()["icon"].as_str(), card.props()["tone"].as_str()), (Some("download"), Some("info")));
        let answers = card.child_nodes()[1].child_nodes();
        assert_eq!(
            (answers[0].props()["text"].as_str(), answers[1].props()["text"].as_str()),
            (Some("Download"), Some("Skip this build"))
        );
        // Its download is a notification in the bell, which nothing pulses for yet.
        let bell = find(region(&v, 1), "sand.notices").expect("the bell");
        assert_eq!(
            (bell.props()["role"].as_str(), bell.props()["tone"].as_str()),
            (Some("sand.notices"), Some("accent"))
        );
        assert_eq!(bell.props()["text"], "1");
        let row = &bell.props()["items"][1];
        assert!(row["label"].as_str().unwrap().contains("new image 31%"));
        assert_eq!(row["disabled"], true, "a download under way asks nothing");
    }

    #[test]
    fn a_ready_image_is_a_notification_that_offers_the_restart_again() {
        let mut info = info();
        info.image = Some(crate::update::Status { text: "new image ready".into(), ready: true });
        let v = view(&Transcript::default(), &Composer::default(), &info);
        let bell = find(region(&v, 1), "sand.notices").expect("the bell");
        assert_eq!(bell.props()["tone"], "warning", "waiting on the person: amber, and it pulses");
        let row = &bell.props()["items"][1];
        assert_eq!((row["id"].as_str(), row.get("disabled")), (Some("image"), None));
        assert!(find(region(&v, 2), "sand.image").is_none(), "nothing at the top right");
        // Opened once, it is read: still one notification, no longer pulsing.
        let mut t = Transcript::default();
        t.seen_notices.push("image-ready".into());
        let v = view(&t, &Composer::default(), &info);
        let bell = find(region(&v, 1), "sand.notices").expect("the bell");
        assert_eq!((bell.props()["tone"].as_str(), bell.props()["text"].as_str()), (Some("accent"), Some("1")));
        assert!(bell.props()["items"][1].get("disabled").is_none(), "read, it still offers the restart");
        // With nothing to tell, the bell stays, muted, and says so.
        info.image = None;
        let v = view(&Transcript::default(), &Composer::default(), &info);
        let bell = find(region(&v, 1), "sand.notices").expect("the bell");
        assert_eq!((bell.props()["tone"].as_str(), bell.props().get("text")), (Some("muted"), None));
        assert_eq!(bell.props()["items"][1]["disabled"], true);
    }

    #[test]
    fn pasted_images_show_as_tiles_in_the_composer_and_the_message() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        let image = Image {
            id: 1,
            data: std::sync::Arc::new(vec![0; 2048]),
            mime: "image/png".into(),
            name: "Image 1".into(),
            dims: Some((640, 480)),
            blob: Some("ab12".into()),
        };
        let mut composer = Composer::default();
        composer.images.push(image.clone());
        let v = view(&t, &composer, &info());
        let tiles = find(region(&v, 1), "sand.attachments").expect("the composer's images");
        let tile = tiles.child_nodes()[0].props();
        assert_eq!(
            (tile["blob"].as_str(), tile["meta"].as_str(), tile["removable"].as_bool()),
            (Some("ab12"), Some("640×480"), Some(true))
        );
        assert_eq!(tile["actions"][0]["act"], "open", "Tern holds it: it previews in the pane");
        assert_eq!(tile["variant"], "chip", "Tern draws a tile without its action icons");
        t.preview = Some(Preview { name: image.name.clone(), blob: image.blob.clone().unwrap(), dims: image.dims });
        let v = view(&t, &composer, &info());
        let overlay = find(region(&v, 2), "sand.preview").expect("the preview");
        assert_eq!(overlay.props()["head"], "Image 1 · 640×480");
        let picture = overlay.child_nodes().iter().find(|n| n.kind() == "image").expect("the image");
        assert_eq!(picture.props()["blob"], "ab12");
        t.preview = None;
        t.prompt(
            &super::super::model::Prompt { text: "what is this?".into(), images: vec![image], ..Default::default() },
            Instant::now(),
        );
        let v = view(&t, &Composer::default(), &info());
        let card = &region(&v, 0)[0];
        assert_eq!(card.child_nodes()[0].props()["role"], "sand.attachments");
        assert_eq!(card.child_nodes()[0].child_nodes()[0].props()["removable"], false);
    }

    #[test]
    fn inspector_shows_live_approvals_and_a_snapshot_of_the_active_sandbox() {
        use crate::native::inspector::{Inspector, Snapshot};
        let mut t = Transcript::default();
        t.network.push(crate::network::Approval {
            id: "approval".into(),
            host: "pending.example".into(),
            options: vec![crate::network::Choice { id: "once".into(), label: "Allow once".into() }],
        });
        t.inspector = Some(Inspector {
            request: Default::default(),
            cwd: "/tmp/checkout".into(),
            snapshot: Some(Snapshot {
                status: Some("running".into()),
                connections: Some(vec!["Allowed · github.com".into()]),
                log: None,
                ports: Default::default(),
            }),
        });
        let v = view(&t, &Composer::default(), &info());
        let sheet = find(region(&v, 2), "sand.inspector").unwrap();
        assert_eq!(sheet.props()["modal"], true);
        fn gather(node: &Node<Msg>, out: &mut String) {
            out.push_str(&format!("{:?}", node.props()));
            for child in node.child_nodes() {
                gather(child, out);
            }
        }
        let mut text = String::new();
        gather(sheet, &mut text);
        for label in [
            "claude-app",
            "/tmp/checkout",
            "pending.example",
            "Allow once",
            "Allowed · github.com",
            "sbx mcp auth github",
            "/src/app",
            "read-write",
            "Show last lines",
        ] {
            assert!(text.contains(label), "{label}");
        }
    }

    #[test]
    fn the_sandbox_panel_shows_each_mcp_server() {
        let mut t = Transcript::default();
        t.turn = Turn::Idle;
        let t = t;
        // The button's tone, and the icon and detail of each MCP row, which follow the name and the API.
        let shown = |info: &Info| -> (String, Vec<(String, String)>) {
            let tone = sandbox_button(&t, info).props()["tone"].as_str().unwrap().to_string();
            let rows = sandbox_rows(&t, info).into_iter().skip(2);
            (tone, rows.map(|(icon, _, detail)| (icon, detail)).collect())
        };
        let with =
            |state| Info { mcp: Vec::new(), agent_mcp: vec![Server { name: "gateway".into(), state }], ..info() };
        for (state, tone, icon, detail) in [
            (ServerState::Connected, "accent", "check", "connected"),
            (ServerState::Connecting, "accent", "clock", "connecting"),
            (ServerState::NeedsAuth, "accent", "warn", "needs authorization"),
            (ServerState::Failed, "warning", "x-circle", "failed"),
            (ServerState::Disabled, "accent", "minus", "disabled"),
            (ServerState::Unreported, "accent", "help", "attached; the agent does not report its state"),
        ] {
            assert_eq!(shown(&with(state)), (tone.to_string(), vec![(icon.to_string(), detail.to_string())]));
        }
        // None yet, and none at all.
        for (mcp_awaited, label) in
            [(true, "The agent's servers show after your first message"), (false, "No MCP servers")]
        {
            let info = Info { mcp: Vec::new(), agent_mcp: Vec::new(), mcp_awaited, ..info() };
            let rows = sandbox_rows(&t, &info);
            assert!(rows[2..].iter().any(|(_, shown, _)| shown == label), "{rows:?}");
        }
    }

    #[test]
    fn the_sandbox_panel_has_its_actions_at_the_head_and_chips_on_the_mounts() {
        let mut t = Transcript::default();
        t.sandbox_open = true;
        let mut info = info();
        let docs = Mount { path: "/src/docs".into(), mode: Mode::Ro };
        info.mounts = MountSet::from_list(vec![Mount::rw("/src/app"), docs]);
        // Nothing to inspect, nor a shell to open, before it runs.
        let v = view(&t, &Composer::default(), &info);
        assert!(find(region(&v, 2), "sand.sandbox.actions").is_none());

        t.turn = Turn::Idle;
        let v = view(&t, &Composer::default(), &info);
        let panel = &region(&v, 2)[0];
        assert_eq!(panel.props()["role"], "sand.sandbox");
        assert_eq!(panel.props()["anchor"], json!({"node": SANDBOX, "side": "above"}));
        assert_eq!(panel.props()["actions"]["outside"], "close");
        let actions = find(panel.child_nodes(), "sand.sandbox.actions").unwrap();
        let labels: Vec<&str> = actions.child_nodes().iter().map(|n| n.props()["text"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Inspect sandbox", "Open shell"]);

        let mounts = mount_rows(&info);
        let texts = |row: &Node<Msg>| -> Vec<String> {
            row.child_nodes()[1..].iter().map(|n| n.props()["text"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(texts(&mounts[0]), ["/src/app", "primary", "read-write"]);
        assert_eq!(texts(&mounts[1]), ["/src/docs", "read-only"]);
        let title = mounts[1].props()["title"].as_str().unwrap();
        assert_eq!(title, "/src/docs\nThe sandbox can read the files here, not change them");

        info.mounts = MountSet::default();
        let rows = sandbox_rows(&t, &info);
        assert_eq!(rows.last().unwrap().1, "No mounts");
    }

    #[test]
    fn a_described_command_heads_with_its_description_and_shows_the_command_in_its_body() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Working;
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "`cargo test`", "kind": "execute",
                "status": "in_progress", "rawInput": {"command": "cargo test", "description": "Run the tests"},
                "content": [{"type": "content", "content": {"type": "text", "text": "Run the tests"}}]}),
            now,
        );
        let v = view(&t, &Composer::default(), &info());
        let tool = &region(&v, 0)[0];
        assert_eq!(tool.props()["title"], json!("Bash"));
        assert_eq!(tool.props()["target"], json!("Run the tests"));
        assert_eq!(tool.props()["targetKind"], "text");
        assert_eq!(tool.props()["command"], "cargo test");
        let run = find(tool.child_nodes(), "omp.run").unwrap();
        let command = find(run.child_nodes(), "omp.tool.bash.command").unwrap();
        assert_eq!(command.props()["text"], "cargo test");
        // The description sent as content until output comes is not output.
        assert!(find(run.child_nodes(), "omp.tool.bash.output").is_none());
        let working = find(region(&v, 1), "omp.working").unwrap();
        let label = find(working.child_nodes(), "omp.working.label").unwrap();
        assert_eq!(label.props()["text"], "Run the tests");
    }

    #[test]
    fn a_tool_reason_is_visible_in_the_header_and_while_working() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.turn = Turn::Working;
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "other",
                "title": "docs: lookup", "status": "in_progress", "rawInput": {"reason": "Check the SDK version"}}),
            now,
        );
        let v = view(&t, &Composer::default(), &info());
        let tool = &region(&v, 0)[0];
        assert_eq!(tool.props()["title"], "docs: lookup");
        assert_eq!(tool.props()["target"], "Check the SDK version");
        assert_eq!(tool.props()["intent"], "Check the SDK version");
        assert_eq!(find(region(&v, 1), "omp.working.label").unwrap().props()["text"], "Check the SDK version");
    }

    #[test]
    fn search_results_highlight_hits_in_their_source_files() {
        let mut t = Transcript::default();
        let text = "```console\nsrc/a.rs-81-    /// `tools`\nsrc/a.rs:82:    pub tools: bool,\n--\nsrc/a.rs:91:tools\nb.py:3:# tools\n```";
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "s", "kind": "search",
                "title": "Search", "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]}),
            Instant::now(),
        );
        let v = view(&t, &Composer::default(), &info());
        let blocks = region(&v, 0)[0].child_nodes();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind(), "code");
        let props = blocks[0].props();
        assert_eq!(props["path"], "src/a.rs");
        assert_eq!(props["text"], "    /// `tools`\n    pub tools: bool,\ntools");
        assert_eq!(props["nums"], json!([81, 82, 91]));
        assert_eq!(props["marks"], json!([{"line":82,"tone":"accent"},{"line":91,"tone":"accent"}]));
        assert_eq!(blocks[1].props()["path"], "b.py");
    }

    #[test]
    fn grep_keeps_numbers_in_paths_and_source() {
        assert_eq!(grep_line("lib-2-dev/a.rs-8-// b:12:foo"), Some(("lib-2-dev/a.rs", 8, false, "// b:12:foo")));
    }

    #[test]
    fn unnumbered_search_output_is_literal_code() {
        let text = "  # heading\n- **literal** `name`";
        let block: Node<Msg> = search_blocks(text).pop().unwrap().into();
        assert_eq!(block.kind(), "code");
        assert_eq!(block.props()["text"], text);
        assert_eq!(block.props()["lang"], "text");
    }

    fn bash_output(command: &str, status: &str, text: &str) -> (String, Value) {
        let mut t = Transcript::default();
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "s", "kind": "execute",
                "title": "Bash", "status": status, "rawInput": {"command": command},
                "content": [{"type": "content", "content": {"type": "text", "text": text}}]}),
            Instant::now(),
        );
        let v = view(&t, &Composer::default(), &info());
        let output = find(region(&v, 0), "omp.tool.bash.output").unwrap();
        (output.kind().into(), json!(output.props()))
    }

    #[test]
    fn bash_grep_uses_the_source_gutter_with_or_without_filename_prefixes() {
        let (_, plain) = bash_output("grep foo a.rs", "completed", "12:foo");
        assert_eq!(plain["text"], "12:foo");
        for (command, text) in [
            ("grep -n -C 1 'foo|bar' a.rs", "8-    // context\n9:    foo();"),
            ("rg -n 'foo|bar' src", "a.rs-8-    // context\na.rs:9:    foo();"),
        ] {
            let (kind, props) = bash_output(command, "completed", text);
            assert_eq!(kind, "code");
            assert_eq!(props["path"], "a.rs");
            assert_eq!(props["text"], "    // context\n    foo();");
            assert_eq!(props["nums"], json!([8, 9]));
            assert_eq!(props["marks"], json!([{"line":9,"tone":"accent"}]));
        }
    }

    #[test]
    fn bash_excerpts_keep_indentation_and_only_number_known_ranges() {
        for (command, start) in [
            ("sed -n '12,30p' 'a b.rs'", Some(12)),
            ("/bin/bash -lc \"tail -n +9 'a b.rs'\"", Some(9)),
            ("tail -20 'a b.rs'", None),
            ("tail -n 10 'a b.rs'", None),
            ("grep foo 'a b.rs'", None),
        ] {
            let (kind, props) = bash_output(command, "completed", "```console\n    foo();\n```");
            assert_eq!(kind, "code", "{command}");
            assert_eq!(props["path"], "a b.rs");
            assert_eq!(props["text"], "    foo();");
            assert_eq!(props["start"].as_i64(), start);
        }
    }

    #[test]
    fn bash_keeps_terminal_output_for_streams_failures_and_ambiguous_commands() {
        for (command, status, text) in [
            ("tail a.rs", "in_progress", "partial"),
            ("grep foo a.rs", "failed", "error"),
            ("grep foo a.rs | wc -l", "completed", "3"),
            ("sed -i 's/a/b/' a.rs", "completed", "changed"),
            ("tail a.rs b.rs", "completed", "two files"),
            ("tail a.rs; echo done", "completed", "done"),
            ("rg foo", "completed", "\x1b[31mfoo\x1b[0m"),
        ] {
            let (kind, props) = bash_output(command, status, text);
            assert_eq!(kind, "ansi", "{command}");
            assert_eq!(props["text"], text);
        }
    }

    #[test]
    fn codex_terminal_shows_the_script_and_joins_output_chunks() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        let script = r#"echo "hello"; cargo test"#;
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute",
                "title": "echo hello; cargo test", "status": "in_progress",
                "rawInput": {"command": r#"/bin/bash -lc "echo \"hello\"; cargo test""#},
                "_meta": {"terminal_info": {"terminal_id": "t1", "cwd": "/w"}}}),
            now,
        );
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1",
                "_meta": {"terminal_output_delta": {"terminal_id": "t1", "data": "hel"}}}),
            now,
        );
        t.apply(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed",
                "_meta": {"terminal_output_delta": {"terminal_id": "t1", "data": "lo\nerror\n"},
                          "terminal_exit": {"terminal_id": "t1", "exit_code": 1}}}),
            now,
        );
        let v = view(&t, &Composer::default(), &info());
        let tool = &region(&v, 0)[0];
        assert_eq!(tool.props()["target"], "Run the tests");
        assert_eq!(tool.props()["intent"], "Run the tests");
        assert_eq!(tool.props()["command"], script);
        assert_eq!(find(tool.child_nodes(), "omp.tool.bash.command").unwrap().props()["text"], script);
        let output = find(tool.child_nodes(), "omp.tool.bash.output").unwrap();
        assert_eq!(output.props()["text"], "hello\nerror");
    }

    #[test]
    fn a_running_command_shows_its_output_so_far_as_the_terminal_has_it() {
        let (mut t, now) = (Transcript::default(), Instant::now());
        t.apply(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute", "status": "pending",
                "title": "git status -s", "rawInput": {"command": "git status -s", "description": "Show changes"},
                "_meta": {"terminal_info": {"terminal_id": "t1"}}}),
            now,
        );
        let output = |t: &Transcript| {
            let v = view(t, &Composer::default(), &info());
            json!(find(region(&v, 0), "omp.tool.bash.output").unwrap().props())
        };
        let update = |fields: Value| {
            let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1"});
            update.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            update
        };
        t.apply(&update(json!({"_meta": {"terminal_output_delta": {"data": " M a.rs\n"}}})), now);
        // Tern keeps the step the agent works on open only while nothing follows it.
        let v = view(&t, &Composer::default(), &info());
        assert_eq!(region(&v, 0).last().unwrap().kind(), "tool");
        let live = output(&t);
        assert_eq!((&live["text"], &live["follow"]), (&json!(" M a.rs"), &json!(true)));
        let whole = " M a.rs\n```\nx\n```";
        t.apply(&update(json!({"status": "completed", "_meta": {"terminal_output": {"data": whole}}})), now);
        assert_eq!(output(&t)["text"], whole);
    }

    #[test]
    fn long_live_output_keeps_its_last_whole_lines() {
        assert_eq!(last_lines("one\ntwo\nthree", 100), "one\ntwo\nthree");
        assert_eq!(last_lines("one\ntwo\nthree", 7), "three");
        assert_eq!(last_lines("ééé", 3), "é");
    }

    #[test]
    fn codex_commands_show_output_on_success_and_failure() {
        for (status, raw, expected) in [
            ("completed", json!({"aggregated_output": "ok\n", "stdout": "ok\n"}), "ok"),
            (
                "failed",
                json!({"aggregated_output": "", "stdout": "starting\n", "stderr": "error\n"}),
                "starting\nerror",
            ),
        ] {
            let (mut t, now) = (Transcript::default(), Instant::now());
            t.apply(
                &json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute",
                    "status": "in_progress", "rawInput": {"command": "cargo test"}, "content": []}),
                now,
            );
            t.apply(
                &json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": status, "rawOutput": raw}),
                now,
            );
            let v = view(&t, &Composer::default(), &info());
            let output = find(region(&v, 0), "omp.tool.bash.output").unwrap();
            assert_eq!(output.props()["text"], expected);
        }
    }

    #[test]
    fn command_output_loses_its_fence() {
        assert_eq!(unfence("```console\nok\n  done\n```"), "ok\n  done");
        assert_eq!(unfence("```\nok\n```"), "ok");
        assert_eq!(unfence("plain output"), "plain output");
        assert_eq!(unfence("```console\n```"), "");
    }

    #[test]
    fn diffs_show_the_change_with_context() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh";
        let new = "a\nb\nc\nd\nE\nf\ng\nh";
        assert_eq!(
            hunks(Some(old), new),
            json!([{"oldStart": 2, "newStart": 2, "lines": [" b", " c", " d", "-e", "+E", " f", " g", " h"]}])
        );
        assert_eq!(hunks(None, "x\ny"), json!([{"oldStart": 0, "newStart": 1, "lines": ["+x", "+y"]}]));
        assert_eq!(hunks(Some("same"), "same"), json!([{"oldStart": 1, "newStart": 1, "lines": [" same"]}]));
    }

    #[test]
    fn numbers_read_short() {
        assert_eq!(
            (compact(18_000), compact(200_000), compact(1_234_567), compact(950)),
            ("18k".into(), "200k".into(), "1.2M".into(), "950".into())
        );
        assert_eq!(
            (duration(Duration::from_millis(120)), duration(Duration::from_secs(75))),
            ("120ms".into(), "1m 15s".into())
        );
        assert_eq!((cost(0.001), cost(0.256)), ("<$0.01".into(), "$0.26".into()));
    }
}
