"""Which reeve subcommands and flags agents call, from the event log and Claude Code transcripts
(read-only, local; prints counts only, never arguments or prompt text).

Usage: python3 -I primitives.py SINCE(YYYY-MM-DD) OUT.json [UNTIL(YYYY-MM-DDTHH:MM, local)]
"""
import glob, json, os, re, shlex, sys
from collections import Counter, defaultdict
from datetime import datetime

SINCE, UNTIL = 0, float('inf')
STATE = os.path.expanduser('~/.local/state/reeve')
SKIP = ('reeve-trials', 'reeve-vanilla-trial', '-bench-')
GROUPS = {'heavy': {'ls', 'follow', 'stop', 'slots', '__run'}, 'inbox': {'show', 'done'},
          'usage': {'record'}, 'remote': None, 'sandbox': None, 'setup': None, 'hook': None}
WRAPPERS = {'timeout', 'nohup', 'exec', 'time', 'command', 'env', 'gtimeout'}
# Words a command can follow, as in `until ! reeve heavy ls | grep x; do sleep 5; done`.
KEYWORDS = {'if', 'elif', 'then', 'else', 'while', 'until', 'do', '!', '{'}
FLAG = re.compile(r'--?[a-zA-Z][\w-]*')
HEREDOC = re.compile(r"<<-?\s*['\"]?(\w+)['\"]?[^\n]*\n.*?\n\s*\1\b", re.S)
REDIRECT = re.compile(r"\s\d?>>?\s?(&\d|[^\s;&|()]+)")
USAGE = re.compile(r"error: (unexpected argument|unrecognized subcommand|the following required|invalid value|"
                   r"a value is required|the argument|one or more required|unexpected value)")
DENIED = re.compile(r"denied by the Claude Code auto mode classifier|Permission (for this action )?(was |has been )?denied|requires approval", re.I)


def events():
    out = defaultdict(Counter)
    errors = defaultdict(Counter)
    for name in ('events.jsonl.1', 'events.jsonl'):
        try:
            fh = open(os.path.join(STATE, name), errors='replace')
        except OSError:
            continue
        with fh:
            for line in fh:
                try:
                    e = json.loads(line)
                except ValueError:
                    continue
                if not SINCE <= e.get('ts', 0) / 1000 < UNTIL:
                    continue
                cmd = e.get('command', '?')
                if cmd == 'ls' and e.get('label') == 'brief':
                    cmd = 'ls --brief'
                c = out[cmd]
                c['n'] += 1
                c[e.get('actor', '?')] += 1
                if e.get('exit') not in (0, None):
                    c['nonzero'] += 1
                if e.get('error'):
                    errors[cmd][e['error']] += 1
    return {k: dict(v, errors=dict(errors[k])) for k, v in out.items()}


def invocations(cmd):
    """(subcommand, flags before --, agent flags after --, parsed) per reeve call in a shell command."""
    cmd = REDIRECT.sub(' ', HEREDOC.sub('', cmd))
    cmd = ' ; '.join(l for l in cmd.split('\n') if not l.lstrip().startswith('#'))
    try:
        lex = shlex.shlex(cmd, posix=True, punctuation_chars=';&|()')
        lex.whitespace_split = True
        lex.commenters = ''
        tokens = list(lex)
    except ValueError:
        return [(m.group(1), [], [], False) for m in re.finditer(r'(?:^|[;&|(]\s*)reeve\s+([a-z-]+)', cmd)]
    calls, cur, at_cmd = [], None, True
    for t in tokens:
        if t and all(ch in ';&|()' for ch in t):
            cur, at_cmd = None, True
        elif cur is not None:
            cur.append(t)
        elif at_cmd and (re.match(r'^\w+=', t) or t in WRAPPERS | KEYWORDS or re.match(r'^\d+[smh]?$', t)):
            pass
        elif at_cmd and os.path.basename(t) == 'reeve':
            cur = []
            calls.append(cur)
        else:
            at_cmd = False
    return [parse(a) for a in calls]


def flag(arg):
    """The flag's name, or None: a quoted text such as `- a point` also starts with a dash."""
    name = arg.split('=')[0]
    return name if FLAG.fullmatch(name) else None


def parse(args):
    own = args[:args.index('--')] if '--' in args else args
    rest = args[len(own) + 1:]
    flags = [f for a in own if (f := flag(a))]
    words = [a for a in own if not a.startswith('-')]
    if not words:
        sub = {'--skill': 'skill', '--help': 'help', '-h': 'help', '--version': 'version', '-V': 'version'}.get(
            flags[0] if flags else '', '(bare)')
        return sub, [f for f in flags if f not in ('--skill', '--version', '-V')], [], True
    sub = words[0]
    if sub in GROUPS and own.index(sub) + 1 < len(own):
        nxt = own[own.index(sub) + 1]
        if not nxt.startswith('-') and (GROUPS[sub] is None or nxt in GROUPS[sub]):
            sub += ' ' + nxt
    agent = [f for a in rest[:-1] if (f := flag(a))] if sub in ('run', 'handoff') else []
    return sub, flags, agent, True


def text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(c.get('text', '') for c in content if isinstance(c, dict))
    return ''


def transcripts():
    subs = defaultdict(Counter)
    flags = defaultdict(Counter)
    agent_flags = Counter()
    tot = Counter()
    root = os.path.expanduser('~/.claude/projects')
    files = glob.glob(f'{root}/*/*.jsonl') + glob.glob(f'{root}/*/*/subagents/*.jsonl')
    for f in files:
        if any(s in f for s in SKIP):
            continue
        try:
            if os.path.getmtime(f) < SINCE:
                continue
            fh = open(f, errors='replace')
        except OSError:
            continue
        tot['transcripts'] += 1
        pending, last_failed, seen = {}, None, set()
        with fh:
            for line in fh:
                is_call = '"tool_use"' in line and 'reeve' in line
                is_result = pending and '"tool_result"' in line and any(i in line for i in pending)
                if not (is_call or is_result):
                    continue
                try:
                    m = json.loads(line)
                except ValueError:
                    continue
                try:
                    if not SINCE <= datetime.fromisoformat(m.get('timestamp', '').replace('Z', '+00:00')).timestamp() < UNTIL:
                        continue
                except ValueError:
                    continue
                for c in (m.get('message') or {}).get('content') or []:
                    if not isinstance(c, dict):
                        continue
                    if c.get('type') == 'tool_use' and c.get('name') == 'Skill':
                        tot['skill_tool'] += (c.get('input') or {}).get('skill') == 'reeve'
                    elif c.get('type') == 'tool_use' and c.get('name') in ('Bash', 'Monitor'):
                        inp = c.get('input') or {}
                        calls = invocations(str(inp.get('command', '')))
                        for sub, fl, afl, parsed in calls:
                            seen.add(sub)
                            s = subs[sub]
                            s['n'] += 1
                            s['unparsed'] += not parsed
                            s['help'] += '--help' in fl or '-h' in fl
                            s['background'] += bool(inp.get('run_in_background'))
                            s['monitor'] += c['name'] == 'Monitor'
                            s['retry'] += last_failed == sub
                            flags[sub].update(set(fl))
                            agent_flags.update(set(afl))
                        if len(calls) == 1:
                            pending[c.get('id')] = calls[0][0]
                        last_failed = None
                    elif c.get('type') == 'tool_result' and c.get('tool_use_id') in pending:
                        sub = pending.pop(c['tool_use_id'])
                        body = text(c.get('content'))[:4000]
                        s = subs[sub]
                        if USAGE.search(body):
                            s['usage_error'] += 1
                            last_failed = sub
                        elif DENIED.search(body):
                            s['denied'] += 1
                        elif c.get('is_error'):
                            s['failed'] += 1
                            last_failed = sub
        tot['with_reeve'] += bool(seen)
        for sub in seen:
            subs[sub]['sessions'] += 1
    return dict(totals=dict(tot), subcommands={k: dict(v) for k, v in subs.items()},
                flags={k: dict(v) for k, v in flags.items()}, agent_flags=dict(agent_flags))


def briefs():
    """How often a brief restates the manual: briefs since SINCE that name a reeve subcommand."""
    n, named = 0, Counter()
    for f in glob.glob(f'{STATE}/briefs/*.md') + glob.glob(f'{STATE}/reports/*.prompt.md'):
        try:
            if os.path.getmtime(f) < SINCE:
                continue
            body = open(f, errors='replace').read()
        except OSError:
            continue
        n += 1
        named.update(set(re.findall(r'\breeve (run|heavy|send|inbox|watch|wait|report|ls|close|handoff|waiting|usage|pr|rm)\b', body)))
    done = Counter()
    for f in glob.glob(f'{STATE}/reports/*.md'):
        if f.endswith(('.prompt.md', '.pr.md')):
            continue
        try:
            if os.path.getmtime(f) < SINCE:
                continue
            first = (open(f, errors='replace').readline().strip().lower().split() or ['(empty)'])[0].strip('*#:.,')
        except OSError:
            continue
        done[first if first in ('done', 'partial', 'failed') else 'other'] += 1
    return dict(briefs=n, briefs_naming=dict(named), reports=dict(done))


if __name__ == '__main__':
    SINCE = datetime.strptime(sys.argv[1], '%Y-%m-%d').timestamp()
    UNTIL = datetime.fromisoformat(sys.argv[3]).timestamp() if len(sys.argv) > 3 else UNTIL
    result = dict(since=sys.argv[1], until=(sys.argv[3:] or [datetime.now().isoformat(timespec='minutes')])[0],
                  events=events(), transcripts=transcripts(), files=briefs())
    json.dump(result, open(sys.argv[2], 'w'), indent=1, sort_keys=True)
    print(json.dumps(result['transcripts']['totals']), json.dumps(result['files']))
