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
                        page.evaluate('''() => { const s=document.documentElement.style; for(const [k,v] of Object.entries({'bg-layer-1':'#242628','bg-layer-2':'#1c1e20','label-primary':'#ececed','label-secondary':'#b1b3b6','label-tertiary':'#a0a3a6','border-l2':'#45484c','interactive-bg-primary':'#ececed','interactive-label-on-primary':'#252628'}))s.setProperty('--dsw-alias-'+k,v) }''')
                    selector = page.get_by_label('候选选择' if language == 'zh' else 'Candidate selection', exact=True)
                    selector.wait_for()
                    assert selector.input_value() == 'abstain'
                    assert selector.is_enabled(), 'configure policy without turning on scheduler'
                    assert page.locator('#dfg-harnessmm-status').evaluate('(e)=>getComputedStyle(e).position') == 'absolute'
                    assert page.get_by_role('tooltip').count() == 0, 'no default helper paragraphs'
                    assert page.locator('body').evaluate('(e)=>e.scrollWidth<=window.innerWidth'), 'no horizontal overflow'

                    help_button = page.get_by_role('button', name='候选选择信息' if language == 'zh' else 'Candidate selection information', exact=True)
                    help_button.click()
                    tip = page.get_by_role('tooltip')
                    tip.wait_for(state='visible')
                    assert ('费用' if language == 'zh' else 'billable') in tip.inner_text()
                    assert help_button.get_attribute('aria-describedby') == tip.get_attribute('id')
                    box = tip.bounding_box()
                    assert box['x'] >= 0 and box['x'] + box['width'] <= width + 1, 'tooltip stays in viewport'
                    page.keyboard.press('Escape')
                    tip.wait_for(state='hidden')
                    page.keyboard.press('Tab')
                    page.keyboard.press('Shift+Tab')
                    tip.wait_for(state='visible')
                    assert help_button.evaluate('(e)=>e===document.activeElement')
                    assert help_button.evaluate('(e)=>getComputedStyle(e).outlineStyle') != 'none'
                    page.keyboard.press('Escape')
                    page.mouse.move(0, 0)

                    page.get_by_role('tab', name='完整' if language == 'zh' else 'Full', exact=True).click()
                    page.locator('#dfg-hide-writes').check()
                    selector.select_option('model')
                    page.wait_for_function("window.__fixturePosts.length===1 && !document.querySelector('#dfg-harnessmm-selector').disabled")
                    assert page.evaluate('window.__fixturePosts[0]') == {'harnessmmSelector': 'model'}
                    assert not page.locator('#dfg-harnessmm').is_checked()
                    assert page.locator('#dfg-hide-writes').is_checked()
                    assert page.get_by_role('tab', name='完整' if language == 'zh' else 'Full', exact=True).get_attribute('aria-selected') == 'true'
                    page.get_by_role('button', name='保存' if language == 'zh' else 'Save', exact=True).click()
                    page.wait_for_function('window.__fixturePosts.length===2')
                    assert page.evaluate('window.__fixturePosts[1]') == {'surface': 'full', 'hideBuiltinWrites': True}
                    assert selector.input_value() == 'model'
                    page.get_by_role('button', name='保存' if language == 'zh' else 'Save', exact=True).wait_for(state='visible')
                    page.wait_for_function("!document.querySelector('#dfg-harnessmm').disabled")
                    page.locator('#dfg-harnessmm').check()
                    page.wait_for_function("window.__fixturePosts.length===3 && !document.querySelector('#dfg-harnessmm').disabled")
                    assert page.evaluate('window.__fixturePosts[2]') == {'harnessmmEnabled': True}
                    assert selector.input_value() == 'model'
                    assert not errors, errors
                    screenshot = OUT / f'{width}-{theme}-{language}.png'
                    page.screenshot(path=str(screenshot), full_page=True)
                    results.append({'width': width, 'theme': theme, 'language': language, 'passed': True})
                    page.close()
    finally:
        browser.close()
print(json.dumps(results, ensure_ascii=False, indent=2))
