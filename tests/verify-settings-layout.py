import json
from pathlib import Path
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / '.tmp-analysis/settings-layout'
results = []
with sync_playwright() as p:
    browser = p.chromium.launch(headless=True, channel='msedge')
    try:
        for width in [1100, 360]:
            for theme in ['light', 'dark']:
                for language in ['zh', 'en']:
                    page = browser.new_page(viewport={'width': width, 'height': 760})
                    errors = []
                    page.on('pageerror', lambda error: errors.append(str(error)))
                    page.add_init_script(f'window.__fixtureLanguage={json.dumps(language)}')
                    page.goto((OUT / 'index.html').as_uri(), wait_until='networkidle')
                    if theme == 'dark':
                        page.evaluate('''() => { const s=document.documentElement.style; for(const [k,v] of Object.entries({'bg-layer-1':'#242628','bg-layer-2':'#1c1e20','label-primary':'#ececed','label-secondary':'#b1b3b6','label-tertiary':'#a0a3a6','border-l2':'#45484c','button-primary-fill':'#ececed','button-primary-hover':'#dedede','label-primary-foreground':'#252628'}))s.setProperty('--dsw-alias-'+k,v) }''')
                    hide = page.get_by_role('checkbox', name='可替代时隐藏' if language == 'zh' else 'Hide built-in')
                    status = page.get_by_role('checkbox', name='注册' if language == 'zh' else 'Register')
                    save = page.get_by_role('button', name='保存' if language == 'zh' else 'Save', exact=True)
                    discard = page.get_by_role('button', name='放弃' if language == 'zh' else 'Discard', exact=True)
                    hide.wait_for()
                    assert page.locator('input, select, button').count() == 4
                    assert not hide.is_checked() and status.is_checked()
                    assert save.is_disabled() and discard.is_disabled()
                    assert page.locator('body').evaluate('(e)=>e.scrollWidth<=window.innerWidth'), 'no horizontal overflow'
                    page.keyboard.press('Tab')
                    assert hide.evaluate('(e)=>e===document.activeElement')
                    assert hide.evaluate('(e)=>getComputedStyle(e).outlineStyle') != 'none'
                    page.keyboard.press('Space')
                    assert hide.is_checked() and discard.is_enabled()
                    discard.click()
                    assert not hide.is_checked() and status.is_checked()
                    hide.check()
                    status.uncheck()
                    assert page.evaluate('window.__fixturePosts') == []
                    save.click()
                    page.get_by_role('status').wait_for()
                    assert page.evaluate('window.__fixturePosts') == [{'hideBuiltinTools': True, 'statusCommand': False}]
                    assert hide.is_checked() and not status.is_checked()
                    assert save.is_disabled() and discard.is_disabled()
                    assert page.locator('body').evaluate('(e)=>e.scrollWidth<=window.innerWidth')
                    assert not errors, errors
                    screenshot = OUT / f'{width}-{theme}-{language}.png'
                    page.screenshot(path=str(screenshot), full_page=True)
                    results.append({'width': width, 'theme': theme, 'language': language, 'passed': True})
                    page.close()
    finally:
        browser.close()
print(json.dumps(results, ensure_ascii=False, indent=2))
