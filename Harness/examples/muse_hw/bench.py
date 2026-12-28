"""Локальный A/B Muse. Синтетические задания, без доступа к истории KAIC."""
import argparse
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import statistics
import subprocess as sp
import threading
import time

HOME = Path.home()
REPO = "unsloth/Muse-Glimmer-1.5-30B-GGUF"
ROOT = HOME / "models/quality-selection" / REPO.replace("/", "--")
TARGET = ROOT / "Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf"
DRAFT = ROOT / "dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf"
PROMPTS = {
    "hi": "Привет!",
    "ru": "Объясни по-русски в двух предложениях, почему зимой дни короче в северном полушарии.",
    "en": "Explain in two sentences in English why a lunar eclipse cannot occur at a new moon.",
    "science": "Two equal masses moving toward each other at 3 m/s stick together. What fraction of kinetic energy is lost? Justify briefly.",
    "c": "Return only C11 code defining int max2(int a,int b) that returns the larger integer without overflow.",
    "rust": "Return only idiomatic Rust code defining pub fn abs_diff(a: u32, b: u32) -> u32 without overflow.",
    "python": "Return only Python code for def unique(xs) returning a list of unique integers in order of first appearance.",
    "json": 'Return only a JSON object with fields n (integer 7) and square (its square).',
    "tool": "Call read_file exactly once for path src/lib.rs. Do not provide prose.",
    "long": "Write a detailed technical chapter (at least 3500 words) on implementing a concurrent task scheduler in Rust. Include invariants, examples, shutdown, testing and performance.",
    "code": "Write a complete portable C11 implementation of a growable vector of integers with reserve, push, pop, free, overflow checks and a test driver. Include detailed comments.",
}
TOOL = {"type": "function", "function": {"name": "read_file", "description": "Read one file",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}}
clock = time.perf_counter


def sample(pid, stop, rows):
    sensor = next((p.parent / 'temp1_input' for p in Path('/sys/class/hwmon').glob('*/name')
                   if p.read_text().strip() == 'k10temp'), None)
    with sp.Popen(['nvidia-smi', '--query-gpu=memory.used,utilization.gpu,temperature.gpu',
                   '--format=csv,nounits,noheader', '-lms', '250'], stdout=sp.PIPE, text=True) as gpu:
        try:
            for line in gpu.stdout:
                if stop.is_set():
                    break
                rss = int(Path(f'/proc/{pid}/statm').read_text().split()[1]) * os.sysconf('SC_PAGE_SIZE') / 2**20
                rows.append((clock(), rss, *map(float, line.split(',')),
                             float(sensor.read_text()) / 1000 if sensor else None))
        finally:
            gpu.terminate()


def archive():
    # Varied rows avoid pathological continuations of a single repeated token.
    stations = ['Maple', 'Birch', 'Oak', 'Willow', 'Hazel', 'Cedar', 'Palm', 'Beech']
    return ''.join(f'Row {i}: station {stations[i % 8]}, temperature {11*i % 41} C, '
                   f'pressure {960 + 17*i % 80} hPa, humidity {19*i % 95} percent.\n'
                   for i in range(1, 3500))


def fit_context(port, body, token, length):
    data = archive()
    goal = min(length, 65536 - body['max_tokens'] - 96)
    count = min(len(data), 3*goal)
    for _ in range(8):
        chunk = data[:count].rsplit('\n', 1)[0]
        body['messages'][0]['content'] = (
            'Here is an archive of synthetic weather observations. The question is at the end.\n'
            + chunk + '\nEnd of archive. Confirm receipt with only the uppercase word OK.')
        size = count_prompt(port, body, token)
        if abs(size-goal) <= 32:
            return
        count = min(len(data), round(count * (goal-160) / max(1, size-160)))
    raise ValueError(f'Некорректная длина контекста {size}, цель {goal}')


def count_prompt(port, body, token):
    h = http.client.HTTPConnection('127.0.0.1', port, timeout=60)
    try:
        h.request('POST', '/v1/chat/completions/input_tokens', json.dumps(body),
                  {'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token})
        r = h.getresponse()
        if r.status != 200:
            raise RuntimeError(r.read()[:512])
        return int(json.load(r)['input_tokens'])
    finally:
        h.close()


def validate(task, result):
    if result['finish'] == 'length':
        return 'truncated'
    try:
        if task == 'tool':
            ok = result['tool_name'] == 'read_file' and json.loads(result['arguments']) == {'path':'src/lib.rs'}
        elif task == 'json':
            ok = json.loads(result['content']) == {'n':7, 'square':49}
        elif task == 'ctx':
            ok = result['content'].strip().rstrip('.') == 'OK'
        else:
            return 'review' if result['content'].strip() else 'empty'
    except ValueError:
        return 'fail'
    return 'pass' if ok else 'fail'


def request(port, body, pid, samples, token):
    h = http.client.HTTPConnection('127.0.0.1', port, timeout=7200)
    def cpu():
        return sum(map(int, Path(f'/proc/{pid}/stat').read_text().split()[13:15])) / os.sysconf('SC_CLK_TCK')
    cpu0, start = cpu(), clock()
    h.request('POST', '/v1/chat/completions', json.dumps(body), {'Content-Type': 'application/json', 'Authorization': 'Bearer ' + token})
    r = h.getresponse()
    if r.status != 200:
        raise RuntimeError(r.read()[:512])
    ttft = visible = finish = None
    content = name = args = ''
    timings = {}
    for line in r:
        if not line.startswith(b'data:'):
            continue
        if line[5:].strip() == b'[DONE]':
            break
        item = json.loads(line[5:])
        if 'error' in item:
            raise RuntimeError(item['error'])
        timings = item.get('timings', timings)
        for choice in item.get('choices', []):
            finish = choice.get('finish_reason') or finish
            delta = choice.get('delta', {})
            if delta.get('content') or delta.get('tool_calls'):
                visible = visible or clock() - start
            if visible or delta.get('reasoning_content') or delta.get('reasoning'):
                ttft = ttft or clock() - start
            content += delta.get('content') or ''
            for call in delta.get('tool_calls', []):
                f = call.get('function', {})
                name += f.get('name') or ''
                args += f.get('arguments') or ''
    else:
        raise RuntimeError("Неполный SSE")
    end = clock()
    wall = end - start
    h.close()
    obs = [s for s in samples if start <= s[0] <= end]
    return dict(ttft=ttft, visible=visible, wall=wall, e2e=timings['predicted_n']/wall,
                cpu_pct=100*(cpu()-cpu0)/wall, rss_mib=max((s[1] for s in obs), default=None),
                vram_mib=max((s[2] for s in obs), default=None), samples=len(obs),
                gpu_pct=statistics.mean(s[3] for s in obs) if obs else None,
                gpu_c=max((s[4] for s in obs), default=None),
                cpu_c=max((s[5] for s in obs if s[5]), default=None), finish=finish,
                content=content, tool_name=name, arguments=args, **timings)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('out', type=Path)
    parser.add_argument('cases', nargs='+', help='hi ru en science c rust python json tool code:256 long:512 ctx:2048')
    parser.add_argument('--repeat', type=int, default=2)
    parser.add_argument('--temperature', type=float, default=0.2)
    parser.add_argument('--bins', type=Path, default=HOME/'.llama.cpp/build/bin')
    parser.add_argument('--profiles', type=Path, default=HOME/'models/context-tuning/profiles.json')
    parser.add_argument('--extra', default='[]', help='JSON массив флагов llama-server')
    parser.add_argument('--adaptive', action='store_true',
                        help='Окно DFlash2 от 7 до 15 в форке KAIC')
    parser.add_argument('--ctx-output', type=int, default=256,
                        help='Резерв под рассуждения и ответ для заданий ctx')
    parser.add_argument('--by-case', action='store_true', help='Повторы подряд на одном занятом контексте')
    parser.add_argument('--preload', type=Path)
    a = parser.parse_args()
    if not 1 <= a.ctx_output < 65536 - 96:
        parser.error('Резерв и запас в 96 токенов должны оставлять место под вход')
    a.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    p = json.loads(a.profiles.read_text())[REPO]
    if p['context'] != 65536 or p['cache'] != 'q4_0':
        parser.error('Для сравнения требуется профиль Muse 65536 q4_0')
    flags = p['flags'].copy()
    extra = json.loads(a.extra)
    if a.adaptive and '--spec-draft-n-max' not in extra[::2]:
        extra.extend(['--spec-draft-n-max', '15'])
    for k, v in zip(extra[::2], extra[1::2], strict=True):
        if k in flags:
            flags[flags.index(k)+1] = v
        else:
            flags.extend([k, v])
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    cmd = [str(a.bins/'llama-server'), '-m', str(TARGET), '--host', '127.0.0.1', '--port', str(port),
           '-c', '65536', '-fa', 'on', '-fitt', '384', '-t', str(p['threads']), '-ctk', 'q4_0', '-ctv', 'q4_0',
           '-np', '1', '--offline', '--no-webui', '--no-context-shift', '-cram', '2048', '-sps', '0.50',
           *flags, '--model-draft', str(DRAFT)]
    env = dict(LD_LIBRARY_PATH=f'{a.bins}:/opt/cuda/lib64', LLAMA_DFLASH_DEV='0',
               LLAMA_REPACK_CACHE_DIR=str(HOME/'.cache/kaic/repack-cache'))
    if a.repeat < 1:
        parser.error('Нужен хотя бы один прогон')
    if a.adaptive:
        env['LLAMA_DFLASH_ADAPTIVE'] = '1'
    if a.preload:
        env['LD_PRELOAD'] = str(a.preload.resolve())
    token = secrets.token_hex(32)
    key = a.out/'key'
    with key.open('x') as f:
        f.write(token)
    cmd.extend(['--api-key-file', str(key)])
    start = clock()
    with (a.out/'server.log').open('w') as log:
        try:
            proc = sp.Popen(cmd, env=env, stdout=log, stderr=log)
        except OSError:
            key.unlink(missing_ok=True)
            raise
        stop, samples = threading.Event(), []
        th = threading.Thread(target=sample, args=(proc.pid, stop, samples), daemon=True)
        try:
            while proc.poll() is None and clock()-start < 180:
                h = http.client.HTTPConnection('127.0.0.1', port, timeout=2)
                try:
                    h.request('GET', '/health')
                    if h.getresponse().status == 200:
                        break
                except OSError:
                    pass
                finally:
                    h.close()
                time.sleep(.05)
            else:
                raise RuntimeError('Сервер не запустился')
            key.unlink()
            ready = clock()-start
            if a.adaptive and 'adaptive DFlash2, n_max =' not in (a.out/'server.log').read_text():
                raise RuntimeError('Сервер не подтвердил адаптивное окно DFlash2. Проверьте форк и n_max > 7.')
            print(a.out, 'ready', ready, flush=True)
            (a.out/'config.json').write_text(json.dumps(dict(cmd=cmd, ready=ready, env=env)))
            th.start()
            order = ((case, rep) for rep in range(a.repeat) for case in a.cases)
            if a.by_case:
                order = ((case, rep) for case in a.cases for rep in range(a.repeat))
            for case, rep in order:
                task, _, n = case.partition(':')
                prompt = PROMPTS[task] if task != 'ctx' else ''
                limit = a.ctx_output if task == 'ctx' else int(n or 256)
                body = dict(messages=[dict(role='user', content=prompt)], max_tokens=limit, stream=True,
                            cache_prompt=True, seed=231+rep, temperature=a.temperature)
                if task == 'tool':
                    body.update(tools=[TOOL], tool_choice='auto')
                if task == 'ctx':
                    fit_context(port, body, token, int(n))
                try:
                    rec = request(port, body, proc.pid, samples, token)
                except RuntimeError as err:
                    if task != 'ctx' or 'peg-native' not in str(err):
                        raise
                    with (a.out/'errors.jsonl').open('a') as fp:
                        print(json.dumps(dict(case=case, rep=rep, error='peg-native')), file=fp)
                    print(case, rep, 'FAIL peg-native', flush=True)
                    continue
                rec['quality'] = validate(task, rec)
                rec.update(case=case, rep=rep, temperature=a.temperature, seed=body['seed'], limit=limit)
                with (a.out/'results.jsonl').open('a') as fp:
                    print(json.dumps(rec, ensure_ascii=False), file=fp)
                print(case, rep, *[round(rec.get(k) or 0, 3) for k in
                      ('ttft','visible','wall','prompt_n','predicted_n','predicted_per_second','draft_n_accepted','draft_n','vram_mib')],
                      rec['finish'], rec['content'][:45].replace('\n',' '), flush=True)
        finally:
            key.unlink(missing_ok=True)
            stop.set()
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=20)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait()
            if th.ident:
                th.join(3)


if __name__ == '__main__':
    main()
