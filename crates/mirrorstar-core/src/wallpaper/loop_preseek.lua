-- MirrorStar 循环点提前 seek（方案 1，单实例、无第二解码器）
--
-- mpv 的 --loop-file 在文件结尾会先等最后 2–3 帧按正常帧率显示完
-- （4K24 约 83ms、4K60 约 50ms），再 seek 回 0 并重建解码器。
-- 这里在 EOF 前提前 seek 回开头，跳过尾帧排空；seek 本身仍会
-- 花费约 19ms（4K60/7.3Mbps）到 46ms（4K24/31Mbps）。
--
-- 默认 trim 按 fps 自适应：max(70ms, 2 帧 + 30ms)。
-- 60fps → 70ms；24fps → 113ms。这样 60fps 不再固定多切 30ms，
-- 24fps 的实际触发点仍落在最后一个可安全 seek 的帧上。
-- 可通过 script-message set-trim <秒> 覆盖，set-trim adaptive 恢复自适应。
local trim_override = nil

local function current_trim()
    if trim_override then
        return trim_override
    end
    local fps = mp.get_property_number("container-fps")
        or mp.get_property_number("estimated-vf-fps")
        or 30
    return math.max(0.07, 2 / fps + 0.03)
end

mp.register_script_message("set-trim", function(v)
    if v == "adaptive" then
        trim_override = nil
        mp.msg.info("preseek trim=adaptive")
    else
        local n = tonumber(v)
        if n and n > 0 then
            trim_override = n
            mp.msg.info(string.format("preseek trim=%.3f", n))
        end
    end
end)

local duration = nil
local armed = true

local function maybe_seek()
    if not armed or not duration then
        return
    end
    local t = mp.get_property_number("time-pos")
    local trim = current_trim()
    if t and t >= duration - trim then
        armed = false
        mp.msg.info(string.format(
            "preseek at %.3f (duration=%.3f trim=%.3f cut=%.3f)",
            t, duration, trim, duration - t
        ))
        mp.commandv("seek", 0, "absolute")
        mp.add_timeout(0.25, function()
            armed = true
        end)
    end
end

mp.observe_property("duration", "number", function(_, v)
    duration = v
end)
mp.observe_property("time-pos", "number", function()
    maybe_seek()
end)
mp.set_property("keep-open", "yes")
