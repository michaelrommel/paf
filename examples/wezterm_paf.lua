-- paf sidebar, for wezterm.
--
-- A stripped down reference extracted from a working configuration. It contains
-- only the paf relevant parts: the environment the daemon needs, a fixed width
-- sidebar pane split off the left of every new window, and the two event handlers
-- that keep it honest.
--
-- Use it as a module next to your wezterm.lua:
--
--     local config = wezterm.config_builder()
--     -- ... your own settings ...
--     require("wezterm_paf").apply(config, {
--         daemon = "/home/you/software/paf/target/release/paf-daemon",
--         cols = 28,
--     })
--     return config
--
-- Or read it and copy the pieces you want. Nothing here depends on the rest of
-- the file, and every handler is wrapped in pcall so a sidebar problem can never
-- stop the rest of your configuration from loading.

local wezterm = require("wezterm")
local act = wezterm.action
local mux = wezterm.mux

local M = {}

local defaults = {
	-- Absolute path to the paf-daemon binary.
	daemon = "paf-daemon",
	-- Sidebar width in cells. The sidebar adapts to whatever it is given: it
	-- truncates labels and branch names with an ellipsis, so pick whatever suits
	-- your branch names. Around 28 to 35 is comfortable.
	cols = 32,
	-- Login shell that outlives the daemon, so quitting the sidebar with `q` does
	-- not collapse the split.
	shell = "/bin/sh",
	-- Bind this to jump between the sidebar and your work pane. Set to nil to skip.
	toggle_key = { key = "Tab", mods = "CTRL" },
	-- Anything wider than this is an ordinary split, not a sidebar. Used by the
	-- fallback in resolve_sidebar below.
	max_sidebar_cols = 60,
}

local cfg = {}

--------------------------------------------------------------------------------
-- Environment
--------------------------------------------------------------------------------

-- The daemon raises the tmux pane with `wezterm cli activate-pane`, so it has to
-- know which wezterm binary talks to the GUI you are actually looking at.
--
-- Under WSL that is not the obvious one. The Windows GUI is a native process, so a
-- pane running inside WSL must call `wezterm.exe`; the Linux `wezterm` on the WSL
-- PATH would happily start its own mux server and talk to that instead, and the
-- click would appear to do nothing.
--
-- WSLENV is what carries a variable across the Windows/WSL boundary: only names
-- listed there cross. WezTerm contributes TERM, COLORTERM, TERM_PROGRAM and
-- TERM_PROGRAM_VERSION of its own, but assigning `set_environment_variables`
-- replaces that wholesale, so they have to be listed again or terminal capability
-- detection inside WSL breaks.
local function paf_environment()
	local env = {}
	if wezterm.target_triple == "x86_64-pc-windows-msvc" then
		env.PAF_WEZTERM_BIN = "wezterm.exe"
		env.WSLENV = "TERM:COLORTERM:TERM_PROGRAM:TERM_PROGRAM_VERSION:PAF_WEZTERM_BIN"
	else
		env.PAF_WEZTERM_BIN = "wezterm"
	end
	return env
end

--------------------------------------------------------------------------------
-- Finding the sidebar again
--------------------------------------------------------------------------------

-- wezterm.GLOBAL is shared by every window of one gui process, which is exactly
-- the scope we want: only one sidebar may exist, because the daemon owns a TCP
-- port and a second one refuses to start.
local function sidebar_alive()
	local pane_id = wezterm.GLOBAL.paf_sidebar_pane
	if pane_id == nil then
		return false
	end
	-- mux.get_pane raises for an id that no longer exists rather than returning
	-- nil, which is the normal case once the sidebar has been closed. Closing it
	-- therefore lets the next new window recreate it.
	local ok, pane = pcall(mux.get_pane, pane_id)
	return ok and pane ~= nil
end

-- Normally GLOBAL remembers the pane from when the split was created. That breaks
-- down if the sidebar was recreated by hand, so fall back to the narrowest pane of
-- the active tab, which is the sidebar by construction. This mirrors the discovery
-- the daemon itself does from the other side, for the same reason: wezterm exposes
-- no way for a pane to identify itself.
local function resolve_sidebar(window)
	local id = wezterm.GLOBAL.paf_sidebar_pane
	if id ~= nil then
		local ok, existing = pcall(mux.get_pane, id)
		if ok and existing ~= nil then
			return existing
		end
	end

	local ok_tab, tab = pcall(function()
		return window:active_tab()
	end)
	if not ok_tab or tab == nil then
		return nil
	end

	local best, best_width = nil, nil
	for _, info in ipairs(tab:panes_with_info()) do
		if best_width == nil or info.width < best_width then
			best, best_width = info.pane, info.width
		end
	end
	-- Only adopt something that is plausibly a sidebar, never an ordinary split.
	if best == nil or best_width == nil or best_width > cfg.max_sidebar_cols then
		return nil
	end
	wezterm.GLOBAL.paf_sidebar_pane = best:pane_id()
	return best
end

-- A sidebar belonging to a different window must never be touched, or resizing one
-- window would yank the sidebar of another.
local function belongs_to(sidebar, window)
	local ok, sidebar_window = pcall(function()
		return sidebar:window()
	end)
	if not ok or sidebar_window == nil then
		return true
	end
	return sidebar_window:window_id() == window:window_id()
end

--------------------------------------------------------------------------------
-- Creating it
--------------------------------------------------------------------------------

local function split_sidebar(pane)
	-- The daemon runs under a login shell that stays behind when it exits, so
	-- quitting the sidebar with `q` leaves the pane and the layout intact.
	local args = { cfg.shell, "-lc", cfg.daemon .. "; exec " .. cfg.shell .. " -l" }

	-- pane:split takes a plain number for `size`: values >= 1 are a cell count,
	-- values < 1 are a fraction of the available space. The `{ Cells = n }` table
	-- form belongs to the SplitPane key assignment, not to this API.
	local ok, sidebar = pcall(function()
		return pane:split({
			direction = "Left",
			size = cfg.cols,
			args = args,
		})
	end)
	if ok and sidebar ~= nil then
		return sidebar
	end
	wezterm.log_error("paf: split failed: " .. tostring(sidebar))
	return nil
end

local function spawn_sidebar(pane)
	if sidebar_alive() then
		return
	end
	local sidebar = split_sidebar(pane)
	if sidebar == nil then
		wezterm.log_error("paf: could not create sidebar")
		return
	end
	wezterm.GLOBAL.paf_sidebar_pane = sidebar:pane_id()
	-- Leave the focus on the shell, not on the sidebar.
	pane:activate()
end

--------------------------------------------------------------------------------
-- Keeping it at the right width
--------------------------------------------------------------------------------

-- wezterm rescales panes proportionally when the window is resized, so a narrow
-- sidebar in a small window grows into a wide one as soon as the window is
-- enlarged. Nudge it back whenever the geometry changes.
local function pin_sidebar(window)
	local sidebar = resolve_sidebar(window)
	if sidebar == nil or not belongs_to(sidebar, window) then
		return
	end
	local dims = sidebar:get_dimensions()
	if dims == nil or dims.cols == nil then
		return
	end
	local delta = cfg.cols - dims.cols
	if delta == 0 then
		return
	end
	if delta > 0 then
		window:perform_action(act.AdjustPaneSize({ "Right", delta }), sidebar)
	else
		window:perform_action(act.AdjustPaneSize({ "Left", -delta }), sidebar)
	end
end

--------------------------------------------------------------------------------
-- Jumping to it and back
--------------------------------------------------------------------------------

M.toggle_sidebar = wezterm.action_callback(function(window, pane)
	local sidebar = resolve_sidebar(window)
	if sidebar == nil or not belongs_to(sidebar, window) then
		return
	end
	if pane:pane_id() ~= sidebar:pane_id() then
		sidebar:activate()
		return
	end
	-- Already in the sidebar, so go back to the other pane of this tab.
	local ok_tab, tab = pcall(function()
		return sidebar:tab()
	end)
	if not ok_tab or tab == nil then
		return
	end
	for _, other in ipairs(tab:panes()) do
		if other:pane_id() ~= sidebar:pane_id() then
			other:activate()
			return
		end
	end
end)

--------------------------------------------------------------------------------
-- Wiring
--------------------------------------------------------------------------------

-- wezterm calls every registered handler for an event, so these compose with your
-- own `window-config-reloaded` and `window-resized` handlers rather than replacing
-- them. Registering happens once, at require time.
wezterm.on("window-resized", function(window, _pane)
	local ok, err = pcall(pin_sidebar, window)
	if not ok then
		wezterm.log_error("paf: pinning sidebar failed: " .. tostring(err))
	end
end)

-- There is no "window created" event, and window-config-reloaded fires on every
-- config reload as well, so remember which windows have been seen. The key is
-- namespaced so it cannot collide with the same trick elsewhere in your config.
wezterm.on("window-config-reloaded", function(window, pane)
	local id = "win_" .. window:window_id()
	local seen = wezterm.GLOBAL.paf_seen_windows or {}
	local is_new_window = not seen[id]
	seen[id] = true
	wezterm.GLOBAL.paf_seen_windows = seen

	if is_new_window then
		local ok, err = pcall(spawn_sidebar, pane)
		if not ok then
			wezterm.log_error("paf: sidebar setup failed: " .. tostring(err))
		end
	end
end)

--- Merge the paf settings into your config table.
---
--- Returns the config so it can be chained. Options: daemon, cols, shell,
--- toggle_key, max_sidebar_cols.
function M.apply(config, opts)
	cfg = {}
	for key, value in pairs(defaults) do
		cfg[key] = value
	end
	for key, value in pairs(opts or {}) do
		cfg[key] = value
	end

	-- Merge rather than assign, so an existing set_environment_variables survives.
	local env = config.set_environment_variables or {}
	for key, value in pairs(paf_environment()) do
		env[key] = value
	end
	config.set_environment_variables = env

	if cfg.toggle_key ~= nil then
		config.keys = config.keys or {}
		table.insert(config.keys, {
			key = cfg.toggle_key.key,
			mods = cfg.toggle_key.mods,
			action = M.toggle_sidebar,
		})
	end

	return config
end

return M
