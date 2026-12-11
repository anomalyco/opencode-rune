// Every URL in the page is relative to the page, so it runs wherever it's mounted (`/rune/` behind a
// proxy that strips it). Opened without the folder's slash, they'd resolve one level up.
if (!/\/$|\.html$/.test(location.pathname)) location.replace(`${location.pathname}/${location.search}${location.hash}`);
