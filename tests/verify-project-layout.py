"""Exercise the actual built sidebar and project HTTP route in a local browser."""
import subprocess
from pathlib import Path
from playwright.sync_api import sync_playwright, expect

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / 'output/playwright'
OUT.mkdir(parents=True, exist_ok=True)
server = subprocess.Popen(['node','--experimental-transform-types','tests/serve-project-layout.mjs'],cwd=ROOT,stdout=subprocess.PIPE,stdin=subprocess.PIPE,text=True)
try:
    url = server.stdout.readline().strip()
    assert url.startswith('http://127.0.0.1:'), url
    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True,channel='msedge')
        for width, theme in [(320,'light'), (416,'dark'), (840,'light')]:
            page = browser.new_page(viewport={'width':width,'height':640},color_scheme=theme)
            errors=[]
            page.on('pageerror',lambda e:errors.append(str(e)))
            page.set_default_timeout(8000)
            page.goto(url)
            side = page.get_by_role('region',name='台账滚动区')
            def button(name): return page.get_by_role('button',name=name,exact=True)
            def fits():
                assert side.evaluate('(e)=>e.scrollWidth<=e.clientWidth+1 && document.body.scrollWidth<=innerWidth')
                assert not errors, errors
            page.get_by_role('tab',name='施工线').focus()
            page.keyboard.press('ArrowLeft')
            expect(page.get_by_role('tab',name='计划')).to_be_focused()
            expect(page.locator('.dfg-task')).to_have_count(12)
            fits()
            page.screenshot(path=str(OUT/f'plan-{width}.png'))
            side.focus()
            page.keyboard.press('End')
            expect(button('发布')).to_be_in_viewport()
            page.mouse.move(130,320)
            page.mouse.wheel(0,-2400)
            expect(page.get_by_role('tab',name='计划')).to_be_in_viewport()
            button('管理').click()
            name=f'联调工作区 {width}'
            page.get_by_label('新工程名称').fill(name)
            button('新建共享工程').click()
            expect(page.locator('.dfg-plan-head').first).to_contain_text(name)
            page.get_by_label('任务标题').fill('集成验收')
            button('添加任务').click()
            page.locator('.dfg-task summary').first.click()
            page.get_by_label('状态 1').select_option('blocked')
            button('保存').click()
            expect(page.locator('.dfg-task summary')).to_contain_text('阻塞')
            page.get_by_label('话题内容').fill('等待复核')
            button('发布').click()
            expect(page.locator('.dfg-topic')).to_contain_text('等待复核')
            button('管理').click()
            button('归档工程').click()
            button('确认归档').click()
            button('恢复工程').click()
            expect(button('归档工程')).to_be_enabled()
            page.get_by_role('tab',name='文件').click()
            expect(page.locator('.dfg-flow')).to_have_count(3)
            expect(page.locator('.dfg-link-issue')).to_contain_text('./missing')
            button('tests · 1').click()
            expect(page.locator('.dfg-flow')).to_have_count(2)
            fits()
            page.screenshot(path=str(OUT/f'canvas-{width}.png'))
            page.close()
            print(f'{width} {theme} passed')
        browser.close()
finally:
    server.stdin.close()
    server.wait(timeout=10)
