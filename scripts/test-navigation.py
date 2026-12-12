"""Exercise application navigation in a real isolated Windows WebView2 instance.
Run: uv run --with playwright python scripts/test-navigation.py --binary target/debug/native-markdown.exe
"""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import time
import urllib.request

from playwright.sync_api import sync_playwright


parser = argparse.ArgumentParser()
parser.add_argument('--binary', required=True)
args = parser.parse_args()
repo = Path(__file__).resolve().parents[1]
directory = repo / 'tmp' / f'navigation-{time.time_ns()}'
directory.mkdir(parents=True)
filler = '\n\n'.join(f'Paragraph {index}. ' * 18 for index in range(45))
(directory / 'a.md').write_text(f'# Alpha\n\n[Beta](b.md) [Deep](#deep)\n\n{filler}\n\n## Deep\n\n[Beta](b.md)\n\n{filler}', encoding='utf-8')
(directory / 'b.md').write_text(f'# Beta\n\n[Alpha](a.md)\n\n{filler}', encoding='utf-8')
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    port = listener.getsockname()[1]
env = dict(os.environ, APPDATA=str(directory / 'appdata'), TEMP=str(directory), TMP=str(directory),
           NATIVE_MARKDOWN_WEB_PROFILE=str(directory / 'profile'),
           NATIVE_MARKDOWN_WEB_TEST_ARGS=f'--remote-debugging-port={port}')
with (directory / 'app.log').open('w', encoding='utf-8') as log:
    process = subprocess.Popen([str(Path(args.binary).resolve()), str(directory / 'a.md')], env=env, stdout=log, stderr=log)
    try:
        for attempt in range(150):
            try:
                with urllib.request.urlopen(f'http://127.0.0.1:{port}/json', timeout=.5) as response:
                    if json.load(response):
                        break
            except OSError:
                pass
            if process.poll() is not None:
                raise RuntimeError('Application exited during startup')
            time.sleep(.2)
        with sync_playwright() as playwright:
            browser = playwright.chromium.connect_over_cdp(f'http://127.0.0.1:{port}')
            page = browser.contexts[0].pages[0]
            page.wait_for_function('()=>typeof state!=="undefined" && state.historyRevision!==undefined && !loading')
            page.locator('a', has_text='Deep').click()
            page.wait_for_function('()=>scrollY > 1000')
            deep_y = page.evaluate('scrollY')
            page.wait_for_timeout(150)
            page.keyboard.press('Alt+ArrowLeft')
            page.wait_for_function('()=>scrollY < 10')
            page.keyboard.press('Alt+ArrowRight')
            page.wait_for_function('(position)=>Math.abs(scrollY-position)<3', arg=deep_y)
            link = page.locator('a', has_text='Beta').last
            link.scroll_into_view_if_needed()
            page.wait_for_timeout(150)
            link_anchor = page.evaluate('()=>{const anchor=captureAnchor();return {start:anchor.element.dataset.sourceStart,top:anchor.top};}')
            link.click()
            page.wait_for_function('()=>!loading && document.querySelector("h1")?.textContent==="Beta"')
            page.keyboard.press('Alt+ArrowLeft')
            page.wait_for_function('()=>!loading && document.querySelector("h1")?.textContent==="Alpha" && scrollY>1000')
            try:
                page.wait_for_function('(anchor)=>{const block=document.querySelector(`[data-source-start="${anchor.start}"]`);return block && Math.abs(block.getBoundingClientRect().top-anchor.top)<3;}', arg=link_anchor, timeout=5000)
            except Exception:
                print(page.evaluate('()=>({restore:state.historyRestore,anchor:state.historyAnchor,y:scrollY,appliedHistory,loading,blocks:documentBlocks().filter(block=>Math.abs(block.getBoundingClientRect().top)<250).map(block=>({start:block.dataset.sourceStart,top:block.getBoundingClientRect().top}))})'))
                print('Expected', link_anchor)
                raise
            session = page.context.new_cdp_session(page)
            for button, mask, title in [('forward', 16, 'Beta'), ('back', 8, 'Alpha')]:
                for event_type in ['mousePressed', 'mouseReleased']:
                    session.send('Input.dispatchMouseEvent', dict(type=event_type, x=300, y=200, button=button, buttons=mask if event_type=='mousePressed' else 0, clickCount=1))
                page.wait_for_function('(title)=>!loading && document.querySelector("h1")?.textContent===title', arg=title)
            print(json.dumps({'result': 'passed', 'anchor_y': deep_y, 'coverage': ['anchor back/forward', 'cross-document back', 'reading position', 'WebView Alt+arrows', 'WebView mouse back/forward'], 'evidence': str(directory)}, ensure_ascii=False))
    finally:
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=10)
