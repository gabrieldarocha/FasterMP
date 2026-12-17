-- Puts the station in config.luau on the air while this resource runs; it
-- goes off the air when the resource stops.
local ok, why = station.set(RADIO.name, RADIO.url, RADIO.volume)
if ok then
	print("on the air: " .. RADIO.name)
else
	print("not on the air: " .. tostring(why) .. " (check config.luau)")
end

-- How the station is doing, for the server window and admins.
register_command("station", function(src)
	local s = station.get()
	local line
	if not s then
		line = "No station is on the air."
	else
		line = string.format("%s: %s, %d listening%s", s.name, s.state, s.listeners,
			if s.error then " (" .. s.error .. ")" else "")
	end
	if src == 0 then print(line) else notice(src, line) end
end, {help = "how the server's radio station is doing", restricted = true, usage = "/station"})
