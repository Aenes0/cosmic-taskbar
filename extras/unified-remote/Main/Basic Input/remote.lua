
dragging = false;

local mouse = libs.mouse;

local function click(button)
	mouse.down(button);
	os.sleep(30);
	mouse.up(button);
end

function update (r)
	--server.update({id = "touch", text = r });
end

actions.down = function ()
	update("down");
end

actions.up = function ()
	update("up");
end

actions.tap = function ()
	update("tap");
	if (dragging) then
		dragging = false;
		mouse.dragend();
		mouse.up();
	else
		click("left");
	end
end

actions.double = function ()
	update("double");
	click("left");
	os.sleep(30);
	click("left");
end

actions.hold = function ()
	update("hold");
	mouse.down();
	mouse.dragbegin();
	dragging = true;
end

local MOVE_SCALE = 2.5;
local acc_x = 0;
local acc_y = 0;

actions.delta = function (id, x, y)
	update("delta: " .. x .. " " .. y);
	acc_x = acc_x + (x * MOVE_SCALE);
	acc_y = acc_y + (y * MOVE_SCALE);
	local dx = math.modf(acc_x);
	local dy = math.modf(acc_y);
	acc_x = acc_x - dx;
	acc_y = acc_y - dy;
	if dx ~= 0 or dy ~= 0 then
		mouse.moveraw(dx, dy);
	end
end

actions.left = function ()
	click("left");
end

actions.right = function ()
	click("right");
end
