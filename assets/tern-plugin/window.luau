--!strict
-- Shipped and installed by sand, which asks its questions in a card it draws
-- at the top of its own pane. sand only writes that surface (the pane's input
-- is the agent's), so the card's buttons are links:
-- `sand-answer://<allow|pane|always|allpane|deny|hide|show|auto>/<token>/<request path, hex>`. This
-- claims them, checks the token against the request file sand wrote
-- (`<dir>/<n>.sand-ask`, JSON { token }), and writes beside it: the answer as
-- `<n>.sand-answer`, hide and show (the card minimized to an icon, or back)
-- as `<n>.sand-view`; auto (the auto-approve toggle at the top right) as the
-- toggle's own `<n>.sand-answer`. Names made from the request's, never a path a link
-- names; a link without the request's own secret token does nothing.

local SUFFIX = ".sand-ask"

tern.route.link(function(link, _cx)
	local said, token, hex = link.url:match("^sand%-answer://(%a+)/(%x+)/(%x+)$")
	if not said then
		return nil
	end
	local path = hex:gsub("%x%x", function(h: string): string
		return string.char(tonumber(h, 16) :: number)
	end)
	local file = ({ allow = ".sand-answer", pane = ".sand-answer", deny = ".sand-answer", auto = ".sand-answer", always = ".sand-answer", allpane = ".sand-answer", hide = ".sand-view", show = ".sand-view" })[said]
	if file and path:sub(-#SUFFIX) == SUFFIX then
		local ok, request = pcall(function(): any
			return tern.json.decode(tern.fs.read(path))
		end)
		if ok and type(request) == "table" and type(request.token) == "string" and request.token == token then
			-- One short write; sand takes it once it ends in a newline.
			pcall(tern.fs.write, path:sub(1, #path - #SUFFIX) .. file, said .. "\n")
		end
	end
	return { handled = true }
end)
