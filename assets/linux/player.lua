-- Tells FrameBeam what happens in the mpv window. What to do about it and what to draw
-- is decided in overlay.rs, the same way as on Windows.

local function tell(...)
    mp.commandv("script-message", "framebeam", ...)
end

local function tell_size()
    local size = mp.get_property_native("osd-dimensions")
    if size then
        tell("size", size.w, size.h, mp.get_property_number("display-hidpi-scale", 1))
    end
end

mp.observe_property("osd-dimensions", "native", tell_size)
mp.observe_property("display-hidpi-scale", "native", tell_size)

local function tell_mouse(_, mouse)
    if mouse and mouse.hover == false then
        tell("left")
    elseif mouse then
        tell("mouse", mouse.x, mouse.y)
    end
end

mp.observe_property("mouse-pos", "native", tell_mouse)

local function bind(key, action, flags)
    mp.add_forced_key_binding(key, "framebeam-" .. key, action, flags)
end

local keys = {
    ENTER = "enter", KP_ENTER = "enter", ESC = "escape", BS = "backspace",
    UP = "up", DOWN = "down", WHEEL_UP = "wheel_up", WHEEL_DOWN = "wheel_down",
    ["Ctrl+v"] = "paste", ["Shift+INS"] = "paste",
}
for key, name in pairs(keys) do
    bind(key, function() tell("key", name) end, { repeatable = true })
end

bind("MBTN_LEFT", function(event)
    if event.event == "down" then
        -- The click may come before the last movement.
        tell_mouse(nil, mp.get_property_native("mouse-pos"))
        tell("press")
    elseif event.event == "up" then
        tell("release")
    end
end, { complex = true })

bind("any_unicode", function(event)
    if event.event ~= "up" and event.key_text then
        tell("text", event.key_text)
    end
end, { repeatable = true, complex = true })

-- A live stream cannot be paused or rewound.
for _, key in ipairs({
    "LEFT", "RIGHT", "Shift+LEFT", "Shift+RIGHT", "PGUP", "PGDWN", "HOME", "END", "DEL",
    "MBTN_LEFT_DBL", "MBTN_RIGHT", "MBTN_MID", "MBTN_BACK", "MBTN_FORWARD",
    "WHEEL_LEFT", "WHEEL_RIGHT",
    "PLAY", "PAUSE", "PLAYPAUSE", "STOP", "FORWARD", "REWIND", "NEXT", "PREV",
}) do
    bind(key, function() end)
end
