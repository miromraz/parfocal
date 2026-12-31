-- Takes a camera away from the libcamera and V4L2 monitors for as long as parfocald publishes it.

local GRACE_MS = 5000 -- parfocald may only be restarting

local seen = { ["create-libcamera-device"] = {}, ["create-v4l2-device"] = {} }
local watched = {}

local ours = ObjectManager {
  Interest { type = "node", Constraint { "parfocal.camera", "is-present", type = "pw" } }
}

local function is_ours (properties)
  for node in ours:iterate () do
    local path = properties ["api.libcamera.path"]
    if path then
      if path == "/base/" .. node.properties ["parfocal.camera"] then
        return true
      end
    else
      -- "[1, 2]" from parfocald and libcamera, "1" from the V4L2 monitor
      local id = (properties ["device.devids"] or ""):match ("%d+")
      for devid in (node.properties ["device.devids"] or ""):gmatch ("%d+") do
        if devid == id then
          return true
        end
      end
    end
  end
  return false
end

SimpleEventHook {
  name = "parfocal/hide",
  before = { "monitor/libcamera/name-device", "monitor/v4l2/name-device",
             "monitor/libcamera/name-node", "monitor/v4l2/name-node" },
  interests = {
    EventInterest {
      Constraint { "event.type", "c", "create-libcamera-device", "create-v4l2-device",
                   "create-libcamera-device-node", "create-v4l2-device-node" },
    },
  },
  execute = function (event)
    local type = event:get_properties () ["event.type"]
    local cameras = seen [type]
    local properties = event:get_data (cameras and "device-properties" or "node-properties")
    local hidden = is_ours (properties)
    if cameras then
      local monitor, id = event:get_subject (), event:get_data ("device-sub-id")
      cameras [id] = { monitor = monitor, factory = event:get_data ("factory"),
                       properties = properties, hidden = hidden }
      if not watched [type] then
        watched [type] = true
        monitor:connect ("object-removed", function (_, gone) cameras [gone] = nil end)
      end
    end
    if hidden then
      event:stop_processing ()
    end
  end
}:register ()

ours:connect ("object-added", function ()
  for _, cameras in pairs (seen) do
    for id, camera in pairs (cameras) do
      if not camera.hidden and is_ours (camera.properties) then
        camera.hidden = true
        camera.monitor:store_managed_object (id, nil)
      end
    end
  end
end)

ours:connect ("object-removed", function ()
  Core.timeout_add (GRACE_MS, function ()
    local source = Plugin.find ("standard-event-source")
    for type, cameras in pairs (seen) do
      for id, camera in pairs (cameras) do
        if camera.hidden and not is_ours (camera.properties) then
          camera.hidden = false
          local event = source:call ("create-event", type, camera.monitor, nil)
          event:set_data ("device-properties", camera.properties)
          event:set_data ("factory", camera.factory)
          event:set_data ("device-sub-id", id)
          EventDispatcher.push_event (event)
        end
      end
    end
    return false
  end)
end)

ours:activate ()
