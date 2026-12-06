-- Steam's schema sends achievement icons as absolute urls, but the importer used
-- to wrap them in the CDN pattern, storing
-- "https://media.steampowered.com/steamcommunity/public/images/apps/{appid}/https://…/{hash}.jpg.png".
-- Such urls 404, so the UI showed empty icon boxes. Extract the embedded url
-- (everything from the second "http") and strip the ".png" that was appended.
-- Rows without an embedded url (already correct) are left untouched.
UPDATE achievements
SET icon_path = substr(
    icon_path,
    8 + instr(substr(icon_path, 9), 'http'),
    length(icon_path) - 11 - instr(substr(icon_path, 9), 'http')
)
WHERE icon_path LIKE '%/http%'
  AND icon_path LIKE '%.png'
  AND length(icon_path) > 11 + instr(substr(icon_path, 9), 'http');
