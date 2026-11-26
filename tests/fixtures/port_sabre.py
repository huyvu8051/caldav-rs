"""Turn sabre/dav's CalendarQueryValidatorTest data table into a language-neutral
fixture: (ical, calendar-query XML, expected).

The PHP file builds its filters by copy-and-mutate -- `$f2 = $f1; $f2['name']
= 'VTODO';` -- so a plain literal parser is not enough. This is a small
interpreter for exactly the three statement forms the file uses."""
import json, re, sys

src = open(sys.argv[1], encoding='utf-8').read()
body = src[src.index('public function provider()'):]

# --- heredoc blobs -------------------------------------------------------
blobs = {}
for m in re.finditer(r"\$(blob\d+)\s*=\s*<<<yow\n(.*?)\nyow;", body, re.S):
    text = m.group(2)
    # sabre's blobs carry no UID, because its validator does not need one.
    # This server's parser rejects a UID-less object outright -- an object
    # without one is not addressable and cannot be stored -- so without this
    # every row would fail for a reason that has nothing to do with filtering.
    # No filter in the table references UID, so adding one changes nothing
    # about what is being tested. The VCARD blob is left alone: it is there to
    # be rejected.
    if 'BEGIN:VCALENDAR' in text and 'UID:' not in text:
        out, n = [], 0
        for line in text.split(chr(10)):
            out.append(line)
            if line.startswith('BEGIN:V') and line not in ('BEGIN:VCALENDAR',):
                n += 1
                out.append('UID:ported-%s-%d' % (m.group(1), n))
        text = chr(10).join(out)
    blobs[m.group(1)] = text

# --- a tiny PHP value parser --------------------------------------------
class P:
    def __init__(self, s, i=0): self.s, self.i = s, i
    def ws(self):
        while True:
            while self.i < len(self.s) and self.s[self.i] in ' \t\r\n': self.i += 1
            if self.s.startswith('//', self.i):
                self.i = self.s.index('\n', self.i)
            else:
                return
    def value(self):
        self.ws()
        c = self.s[self.i]
        if c == '[':
            self.i += 1
            out, keyed = [], {}
            while True:
                self.ws()
                if self.s[self.i] == ']':
                    self.i += 1
                    return keyed if keyed else out
                v = self.value()
                self.ws()
                if self.s.startswith('=>', self.i):
                    self.i += 2
                    keyed[v] = self.value()
                else:
                    out.append(v)
                self.ws()
                if self.s[self.i] == ',': self.i += 1
        if c in '"\'':
            self.i += 1
            start = self.i
            while self.s[self.i] != c: self.i += 2 if self.s[self.i] == '\\' else 1
            v = self.s[start:self.i]; self.i += 1
            return v.replace("\\'", "'").replace('\\"', '"')
        # `new \DateTime('2011-01-01 10:00:00', new \DateTimeZone('GMT'))`.
        # Scanned rather than matched: the literal contains backslashes and
        # nested parentheses, and a regex for it is unreadable.
        if self.s.startswith('new ' + chr(92) + 'DateTime(', self.i):
            depth, j, strs = 0, self.i, []
            while True:
                ch = self.s[j]
                if ch == '(':
                    depth += 1
                elif ch == ')':
                    depth -= 1
                    if depth == 0:
                        j += 1
                        break
                elif ch == "'":
                    k = self.s.index("'", j + 1)
                    strs.append(self.s[j + 1:k])
                    j = k
                j += 1
            self.i = j
            # Only GMT and UTC appear, and they are the same instant -- so no
            # timezone database is needed. Assert it rather than assume it.
            zone = strs[1] if len(strs) > 1 else 'UTC'
            if zone not in ('UTC', 'GMT'):
                raise ValueError('unhandled timezone ' + repr(zone))
            date, time = strs[0].split(' ')
            return date.replace('-', '') + 'T' + time.replace(':', '') + 'Z'
        for lit, val in (('true', True), ('false', False), ('null', None)):
            if self.s.startswith(lit, self.i): self.i += len(lit); return val
        m = re.match(r'-?\d+', self.s[self.i:])
        if m: self.i += m.end(); return int(m.group())
        # A reference, possibly subscripted:
        # `$filter10['prop-filters'] = $filter6['prop-filters'];`
        m = re.match(r"\$(\w+)((?:\[[^\]]+\])*)", self.s[self.i:])
        if m:
            self.i += m.end()
            keys = [k.strip("'\"") for k in re.findall(r"\[([^\]]+)\]", m.group(2))]
            return ('$', m.group(1), keys)
        raise ValueError(f'cannot parse at {self.s[self.i:self.i+40]!r}')

import copy
filters = {}
# `$fN = <value>;` and `$fN['a']['b'] = <value>;`
for m in re.finditer(r"\$(filter\d+)((?:\[[^\]]+\])*)\s*=\s*", body):
    name, path = m.group(1), m.group(2)
    p = P(body, m.end())
    val = p.value()
    if isinstance(val, tuple) and val[0] == '$':
        ref = filters[val[1]]
        for k in val[2]:
            ref = ref[int(k)] if isinstance(ref, list) else ref[k]
        val = copy.deepcopy(ref)
    keys = [k.strip("'\"[]") for k in re.findall(r"\[([^\]]+)\]", path)]
    if not keys:
        filters[name] = val
    else:
        target = filters[name]
        for k in keys[:-1]:
            target = target[int(k)] if isinstance(target, list) else target[k]
        last = keys[-1]
        if isinstance(target, list): target[int(last)] = val
        else: target[last] = val

# --- filter dict -> CalDAV XML ------------------------------------------
def esc(s):
    return (s.replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;')
             .replace('"', '&quot;'))

def time_range(tr):
    a = []
    if tr.get('start'): a.append(f'start="{esc(tr["start"])}"')
    if tr.get('end'): a.append(f'end="{esc(tr["end"])}"')
    return f'<C:time-range {" ".join(a)}/>' if a else '<C:time-range/>'

def text_match(tm):
    a = []
    if tm.get('collation'): a.append(f'collation="{esc(tm["collation"])}"')
    if tm.get('negate-condition'):
        a.append('negate-condition="yes"')
    attrs = (' ' + ' '.join(a)) if a else ''
    return f'<C:text-match{attrs}>{esc(tm.get("value",""))}</C:text-match>'

def param(pf):
    inner = ''
    if pf.get('is-not-defined'): inner += '<C:is-not-defined/>'
    if pf.get('text-match'): inner += text_match(pf['text-match'])
    return f'<C:param-filter name="{esc(pf["name"])}">{inner}</C:param-filter>'

def prop(pf):
    inner = ''
    if pf.get('is-not-defined'): inner += '<C:is-not-defined/>'
    if pf.get('time-range'): inner += time_range(pf['time-range'])
    if pf.get('text-match'): inner += text_match(pf['text-match'])
    for p in pf.get('param-filters') or []: inner += param(p)
    return f'<C:prop-filter name="{esc(pf["name"])}">{inner}</C:prop-filter>'

def comp(cf):
    inner = ''
    if cf.get('is-not-defined'): inner += '<C:is-not-defined/>'
    if cf.get('time-range'): inner += time_range(cf['time-range'])
    for p in cf.get('prop-filters') or []: inner += prop(p)
    for c in cf.get('comp-filters') or []: inner += comp(c)
    return f'<C:comp-filter name="{esc(cf["name"])}">{inner}</C:comp-filter>'

def query(cf):
    # The PHP test wraps every filter in a VCALENDAR comp-filter itself.
    outer = {'name': 'VCALENDAR', 'comp-filters': [cf], 'prop-filters': [],
             'is-not-defined': False, 'time-range': None}
    return ('<?xml version="1.0" encoding="utf-8"?>'
            '<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">'
            '<D:prop><D:getetag/></D:prop>'
            f'<C:filter>{comp(outer)}</C:filter></C:calendar-query>')

# --- the table -----------------------------------------------------------
table = body[body.index('return ['):]
cases = []
for m in re.finditer(r"\[\$(blob\d+),\s*\$(filter\d+),\s*(-?\d+)\]", table):
    blob, filt, outcome = m.group(1), m.group(2), int(m.group(3))
    cases.append({
        'ical': blobs[blob],
        'query': query(filters[filt]),
        # -1 means "the validator is expected to throw"; this server has no
        # equivalent, so those are carried as `expect: null` and skipped
        # rather than guessed at.
        'expect': None if outcome == -1 else bool(outcome),
        'source': f'{blob}/{filt}',
    })

json.dump(cases, open(sys.argv[2], 'w'), indent=1)
print(f'{len(cases)} cases, {sum(1 for c in cases if c["expect"] is None)} unscored')
