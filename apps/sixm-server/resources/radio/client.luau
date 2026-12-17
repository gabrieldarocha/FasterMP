-- The server's station in the game: an F3 page while you sit in a car, and
-- /radio. The station plays from the car tuned to it (only its driver tunes
-- it), for everyone in and around it; picking a station on the game's radio
-- wheel tunes it away. Players who turned server radio off hear none of it.
local supported = type(station) == "table" and type(station.tune) == "function"
local shown = nil -- what the page shows now: nil (no page), or "on"/"off"

local function publish()
	if type(ui.page) ~= "function" then return end
	local name = supported and station.name() or nil
	local in_car = type(car) == "table" and type(car.model) == "function" and car.model() ~= nil
	local want = nil
	if name and in_car then want = if station.tuned() then "on" else "off" end
	if want == shown then return end
	shown = want
	if not want then
		ui.page(nil)
		return
	end
	ui.page({title = "Radio", rows = {
		{id = "tune", label = if want == "on" then "Turn off " .. name else "Listen to " .. name, state = want == "on"},
	}})
end

local function tune(on: boolean?)
	if not supported then
		return ui.notify("Update FasterMP to hear the server's radio.", 4000)
	end
	local name = station.name()
	if not name then
		return ui.notify("This server has no radio station on the air.", 4000)
	end
	if on == nil then on = not station.tuned() end
	local ok, why = station.tune(on)
	if not ok then
		return ui.notify(why or "The radio can't be tuned now.", 4000)
	end
	ui.notify(if on then "Listening to " .. name .. "." else "Radio off.", 2500)
	publish()
end

local next_look = 0
on("tick", function()
	if now() < next_look then return end
	next_look = now() + 1
	publish()
end)

on("menu_select", function(id)
	if id == "tune" then tune(nil) end
end)

register_command("radio", function(_, args)
	local word = string.lower(args[1] or "")
	if word == "" then return tune(nil) end
	if word == "on" or word == "off" then return tune(word == "on") end
	ui.notify("Use /radio, /radio on or /radio off, in the driver's seat.", 4000)
end, {help = "tunes the car you drive to the server's radio station", usage = "/radio [on|off]",
	details = {"no value: switches it", "on: listen to the server's station", "off: turn it off"}, complete = {{"on", "off"}}})
