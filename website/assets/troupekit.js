const TROUPEKIT_THEMES = ['rust-dark', 'rust'];
const TROUPEKIT_STOCK_THEMES = ['light', 'coal', 'navy', 'ayu'];
const TROUPEKIT_THEME_ICONS =
    '<span class="fa-svg troupekit-theme">' +
    '<svg class="ln i-sun" viewBox="0 0 24 24" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/></svg>' +
    '<svg class="ln i-moon" viewBox="0 0 24 24" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z"/></svg>' +
    '</span>';
const TROUPEKIT_PDF_ICON =
    '<span class="fa-svg"><svg viewBox="0 0 384 512"><path d="M64 0C28.7 0 0 28.7 0 64V448c0 35.3 28.7 64 64 64H320c35.3 0 64-28.7 64-64V160H256c-17.7 0-32-14.3-32-32V0H64zM256 0V128H384L256 0zM216 232V334.1l31-31c9.4-9.4 24.6-9.4 33.9 0s9.4 24.6 0 33.9l-72 72c-9.4 9.4-24.6 9.4-33.9 0l-72-72c-9.4-9.4-9.4-24.6 0-33.9s24.6-9.4 33.9 0l31 31V232c0-13.3 10.7-24 24-24s24 10.7 24 24z"/></svg></span>' +
    '<span class="label">PDF</span>';
const TROUPEKIT_CLOSE_ICON =
    '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round"><path d="M6 6l12 12M18 6L6 18"/></svg>';

/**
 * Puts one of the two site themes on the page. Light saves 'rust' under
 * mdbook-theme; dark clears the key, since book.js only accepts saved
 * themes that have a stock menu button and dark is the default anyway.
 * Input: 'rust-dark' or 'rust'. Output: none; html class and label change.
 */
function troupekitApplyTheme(theme, button) {
    console.assert(TROUPEKIT_THEMES.includes(theme), 'unknown theme ' + theme);
    const html = document.documentElement;
    html.classList.remove(...TROUPEKIT_THEMES, ...TROUPEKIT_STOCK_THEMES);
    html.classList.add(theme);
    const next = theme === 'rust' ? 'dark' : 'light';
    button.title = 'Switch to ' + next;
    button.setAttribute('aria-label', 'Switch to ' + next);
    const meta = document.querySelector('meta[name="theme-color"]');
    if (meta !== null) {
        meta.content = getComputedStyle(html).backgroundColor;
    }
    try {
        if (theme === 'rust') {
            localStorage.setItem('mdbook-theme', theme);
        } else {
            localStorage.removeItem('mdbook-theme');
        }
    } catch (e) {
        console.debug('theme not saved', e);
    }
}

/**
 * Replaces the stock theme menu button with a dark and light switch.
 * rust-dark is the default; any other saved theme falls back to it.
 * Input: none. Output: none; the menu bar button is swapped in place.
 */
function troupekitThemeSwitch() {
    const stock = document.getElementById('mdbook-theme-toggle');
    console.assert(stock !== null, 'mdBook 0.5 theme button');
    const button = stock.cloneNode(false);
    button.removeAttribute('aria-haspopup');
    button.removeAttribute('aria-expanded');
    button.removeAttribute('aria-controls');
    button.innerHTML = TROUPEKIT_THEME_ICONS;
    stock.replaceWith(button);
    let saved = null;
    try {
        saved = localStorage.getItem('mdbook-theme');
    } catch (e) {
        console.debug('theme not read', e);
    }
    troupekitApplyTheme(TROUPEKIT_THEMES.includes(saved) ? saved : 'rust-dark', button);
    button.addEventListener('click', function() {
        const now = document.documentElement.classList.contains('rust') ? 'rust' : 'rust-dark';
        troupekitApplyTheme(now === 'rust' ? 'rust-dark' : 'rust', button);
    });
    window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', function() {
        setTimeout(function() {
            const now = document.documentElement.classList.contains('rust') ? 'rust' : 'rust-dark';
            troupekitApplyTheme(now, button);
        }, 0);
    });
}

/**
 * Adds a Download PDF link to the right of the print button. The PDF is
 * troupekit.pdf at the site root, built in CI from print.html, and opens
 * in a new tab. Input: none. Output: none; one link is added to the menu bar.
 */
function troupekitPdfLink() {
    const right = document.querySelector('#mdbook-menu-bar .right-buttons');
    console.assert(right !== null, 'mdBook 0.5 menu bar');
    const link = document.createElement('a');
    link.className = 'troupekit-pdf';
    link.href = path_to_root + 'troupekit.pdf';
    link.target = '_blank';
    link.rel = 'noopener';
    link.title = 'Download PDF';
    link.setAttribute('aria-label', 'Download PDF');
    link.innerHTML = TROUPEKIT_PDF_ICON;
    const print = right.querySelector('a[href$="print.html"]');
    if (print !== null) {
        print.after(link);
    } else {
        right.prepend(link);
    }
}

/**
 * Copies the theme class from html onto body and keeps it in step, so the
 * page stays themed when a host document replaces or wraps the html element.
 * Input: none. Output: none; body carries the same theme class as html.
 */
function troupekitMirrorTheme() {
    const html = document.documentElement;
    const all = [...TROUPEKIT_THEMES, ...TROUPEKIT_STOCK_THEMES];
    function sync() {
        const theme = all.find((name) => html.classList.contains(name)) ?? 'rust-dark';
        if (!document.body.classList.contains(theme)) {
            document.body.classList.remove(...all);
            document.body.classList.add(theme);
        }
    }
    sync();
    new MutationObserver(sync).observe(html, { attributes: true, attributeFilter: ['class'] });
}

/**
 * Opens the sidebar at every width unless the reader closed it, which
 * book.js saves as mdbook-sidebar = hidden. Adds a close button in the
 * sidebar header and a backdrop that closes it; both show only on narrow
 * screens, where the sidebar lies over the page. Input: none. Output: none.
 */
function troupekitSidebar() {
    const html = document.documentElement;
    const box = document.getElementById('mdbook-sidebar-toggle-anchor');
    const sidebar = document.getElementById('mdbook-sidebar');
    const toggle = document.getElementById('mdbook-sidebar-toggle');
    console.assert(box !== null && sidebar !== null && toggle !== null, 'mdBook 0.5 sidebar');
    let saved = null;
    try {
        saved = localStorage.getItem('mdbook-sidebar');
    } catch (e) {
        console.debug('sidebar state not read', e);
    }
    if (saved !== 'hidden' && !(box.checked && html.classList.contains('sidebar-visible') && sidebar.style.display !== 'none')) {
        html.classList.add('troupekit-no-motion');
        box.checked = true;
        html.classList.add('sidebar-visible');
        sidebar.style.display = '';
        sidebar.setAttribute('aria-hidden', 'false');
        toggle.setAttribute('aria-expanded', 'true');
        sidebar.querySelectorAll('a').forEach((link) => link.setAttribute('tabIndex', 0));
        requestAnimationFrame(() => requestAnimationFrame(() => html.classList.remove('troupekit-no-motion')));
    }
    function close() {
        if (box.checked) {
            toggle.click();
        }
    }
    const head = document.createElement('div');
    head.className = 'troupekit-sidebar-head';
    head.innerHTML = '<span>Contents</span>';
    const button = document.createElement('button');
    button.type = 'button';
    button.id = 'troupekit-sidebar-close';
    button.title = 'Close table of contents';
    button.setAttribute('aria-label', 'Close table of contents');
    button.innerHTML = TROUPEKIT_CLOSE_ICON;
    button.addEventListener('click', close);
    head.append(button);
    sidebar.prepend(head);
    const backdrop = document.createElement('div');
    backdrop.id = 'troupekit-backdrop';
    backdrop.addEventListener('click', close);
    sidebar.after(backdrop);
}

/**
 * Puts the long logo in the menu bar: the curtain tile (the site favicon)
 * and the lowercase wordmark, with "kit" and the dot of the i in brand
 * colours set by the theme CSS. The book title stays for screen readers.
 * Input: none. Output: none; the menu title gets the logo before its text.
 */
function troupekitLogoSlot() {
    const title = document.querySelector('#mdbook-menu-bar .menu-title');
    const icon = document.querySelector('link[rel="icon"]');
    if (title === null || icon === null || title.querySelector('.troupekit-logo') !== null) {
        return;
    }
    const text = document.createElement('span');
    text.className = 'troupekit-title';
    text.append(...title.childNodes);
    const tile = document.createElement('img');
    tile.className = 'troupekit-tile';
    tile.src = icon.href;
    tile.alt = '';
    const dot = document.createElement('span');
    dot.className = 'troupekit-idot';
    dot.textContent = '\u0131';
    const kit = document.createElement('span');
    kit.className = 'troupekit-kit';
    kit.append('k', dot, 't');
    const word = document.createElement('span');
    word.className = 'troupekit-word';
    word.append('troupe', kit);
    const logo = document.createElement('span');
    logo.className = 'troupekit-logo';
    logo.setAttribute('aria-hidden', 'true');
    logo.append(tile, word);
    title.append(logo, text);
    console.assert(title.firstElementChild === logo, 'logo is first in the title');
    console.assert(word.textContent === 'troupek\u0131t', 'wordmark spells troupekit with a dotless i');
}

troupekitMirrorTheme();
troupekitLogoSlot();
troupekitThemeSwitch();
troupekitPdfLink();
troupekitSidebar();
