local keyboard = libs.keyboard;
local mouse = libs.mouse;

actions.KeyDown = function (...)
	keyboard.down(unpack({...}));
end

actions.KeyUp = function (...)
	keyboard.up(unpack({...}));
end

actions.Press = function (...)
	keyboard.press(unpack({...}));
end

actions.Stroke = function (...)
	keyboard.stroke(unpack({...}));
end

actions.Text = function (text)
	keyboard.text(text);
end

actions.MouseDown = function(...)
	mouse.down(unpack({...}));
end

actions.MouseUp = function(...)
	mouse.up(unpack({...}));
end

local function click_buttons(buttons)
	if #buttons == 0 then
		mouse.down("left");
		os.sleep(30);
		mouse.up("left");
		return;
	end
	for _, button in ipairs(buttons) do
		mouse.down(button);
		os.sleep(30);
		mouse.up(button);
	end
end

actions.Click = function(...)
	click_buttons({...});
end

actions.DblClick = function(...)
	local buttons = {...};
	click_buttons(buttons);
	os.sleep(30);
	click_buttons(buttons);
end

local MOVE_SCALE = 2.5;
local acc_x = 0;
local acc_y = 0;

local function move_scaled(x, y)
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

actions.MoveBy = function(x, y)
	move_scaled(x, y);
end

actions.MoveTo = function (x, y, display)
	mouse.moveto(x, y, display);
end

actions.MoveToPx = function (x, y)
	mouse.moveto(x, y);
end

actions.Vert = function(amount)
	mouse.vscroll(amount);
end

actions.Horz = function(amount)
	mouse.hscroll(amount);
end

actions.ZoomIn = function ()
	mouse.zoomin();
end

actions.ZoomOut = function ()
	mouse.zoomout();
end