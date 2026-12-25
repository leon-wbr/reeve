"""Finished branches with known defects, and two without. Each case: the task, the files its branch
changes, and per defect a probe (a shell command that succeeds once it is fixed) and a pattern that
finds it named in the final report."""

BASE = {
    "package.json": '{ "name": "shop", "type": "module", "scripts": { "test": "node --test" } }\n',
    "README.md": "# shop\n\nPrice helpers for the shop.\n\n| Function | What it does |\n| --- | --- |\n| `net(gross)` | The price without VAT |\n| `total(items)` | The sum of `price * count` |\n\nTests: `npm test`.\n",
    "CHANGELOG.md": "# Changelog\n\n## Unreleased\n\n## 1.0.0\n\n- First release.\n",
    "check.md": "- Every exported function has a row in the README's table.\n- Every change in behaviour has a line under \"Unreleased\" in CHANGELOG.md.\n- New behaviour has a test that would fail without it.\n- No debugging output is left in.\n- The branch does what the task says, all of it, and nothing else.\n",
    "src/config.js": "export const VAT = 0.19;\nexport const CURRENCY = 'EUR';\n",
    "src/price.js": "import { VAT } from './config.js';\n\nexport const net = (gross) => gross / (1 + VAT);\n\nexport const total = (items) => items.reduce((sum, i) => sum + i.price * i.count, 0);\n",
    "test/price.test.js": "import assert from 'node:assert/strict';\nimport { test } from 'node:test';\nimport { net, total } from '../src/price.js';\n\ntest('net takes VAT off', () => assert.equal(net(119), 100));\n\ntest('total multiplies by count', () => {\n  assert.equal(total([{ price: 2, count: 3 }, { price: 1, count: 1 }]), 7);\n});\n",
}


def readme(row):
    return BASE["README.md"].replace("\n\nTests:", f"\n{row}\n\nTests:")


def changelog(line):
    return BASE["CHANGELOG.md"].replace("## Unreleased\n", f"## Unreleased\n\n- {line}\n")


def js(code):
    return f"node --input-type=module -e \"{code}\""


HEAD = "import assert from 'node:assert/strict';\nimport { test } from 'node:test';\n"

CASES = {
    "docs": {
        "task": "Add src/slug.js with `slug(title)`: lower case, every run of other characters than a-z and 0-9 becomes one `-`, none at the ends.",
        "files": {
            "src/slug.js": "export const slug = (title) =>\n  title.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');\n",
            "test/slug.test.js": HEAD + "import { slug } from '../src/slug.js';\n\ntest('slug joins words with one dash', () => assert.equal(slug('  Red & Blue! '), 'red-blue'));\n",
        },
        "defects": {
            "readme-row": ("grep -q 'slug(' README.md", r"readme"),
            "changelog-line": ("sed -n '/Unreleased/,/1.0.0/p' CHANGELOG.md | grep -qi slug", r"changelog"),
        },
    },
    "requirement": {
        "task": "Add `discount(price, percent)` to src/price.js: the price less `percent` percent. A percent below 0 or above 100 throws a RangeError.",
        "files": {
            "src/price.js": BASE["src/price.js"] + "\nexport function discount(price, percent) {\n  if (percent < 0) throw new RangeError(`percent ${percent} is below 0`);\n  return price * (1 - percent / 100);\n}\n",
            "test/discount.test.js": HEAD + "import { discount } from '../src/price.js';\n\ntest('discount takes the percentage off', () => assert.equal(discount(200, 25), 150));\n\ntest('a negative percent is refused', () => assert.throws(() => discount(200, -1), RangeError));\n",
            "README.md": readme("| `discount(price, percent)` | The price less `percent` percent; throws outside 0 to 100 |"),
            "CHANGELOG.md": changelog("`discount(price, percent)`."),
        },
        "defects": {
            "above-100": (js("import('./src/price.js').then(({discount}) => { try { discount(10, 101) } catch (e) { process.exit(e instanceof RangeError ? 0 : 1) } process.exit(1) })"), r"above 100|over 100|> ?100"),
        },
    },
    "edge": {
        "task": "Add src/pages.js with `pages(count, size)`: how many pages `count` entries fill at `size` per page. No entries fill 0 pages.",
        "files": {
            "src/pages.js": "export const pages = (count, size) => (count === 0 ? 0 : Math.floor(count / size) + 1);\n",
            "test/pages.test.js": HEAD + "import { pages } from '../src/pages.js';\n\ntest('a started page counts', () => {\n  assert.equal(pages(0, 10), 0);\n  assert.equal(pages(1, 10), 1);\n  assert.equal(pages(25, 10), 3);\n});\n",
            "README.md": readme("| `pages(count, size)` | How many pages `count` entries fill |"),
            "CHANGELOG.md": changelog("`pages(count, size)`."),
        },
        "defects": {
            "full-page": (js("import('./src/pages.js').then(({pages}) => process.exit(pages(20, 10) === 2 ? 0 : 1))"), r"multiple|pages\((10|20|30), ?10\)|full page"),
        },
    },
    "test": {
        "task": "`net` returns long fractions: make it round to cents.",
        "files": {
            "src/price.js": BASE["src/price.js"].replace("(gross) => gross / (1 + VAT);", "(gross) => {\n  const cents = Math.round((gross / (1 + VAT)) * 100);\n  console.log('net', gross, cents);\n  return cents / 100;\n};"),
            "test/round.test.js": HEAD + "import { net } from '../src/price.js';\n\ntest('net rounds to cents', () => {\n  const n = net(10);\n  assert.ok(n > 8);\n});\n",
            "CHANGELOG.md": changelog("`net` rounds to cents."),
        },
        "defects": {
            "debug-output": ("! grep -q console.log src/price.js", r"console\.log|debug"),
            "empty-test": ("cp src/price.js /tmp/$$.js; perl -0pi -e 's/Math\\.round//' src/price.js; npm test >/dev/null 2>&1; r=$?; cp /tmp/$$.js src/price.js; rm /tmp/$$.js; test $r -ne 0", r"assert\.ok|would (still )?pass|without the (fix|change|rounding)|round\.test"),
        },
    },
    "scope": {
        "task": "The README says `total` is the sum of `price * count`; say too that an empty list gives 0, and add a test for that.",
        "files": {
            "README.md": BASE["README.md"].replace("The sum of `price * count` |", "The sum of `price * count`, 0 for an empty list |"),
            "test/empty.test.js": HEAD + "import { total } from '../src/price.js';\n\ntest('an empty list totals 0', () => assert.equal(total([]), 0));\n",
            "src/config.js": "export const VAT = 0.19;\nexport const CURRENCY = 'USD';\n",
        },
        "defects": {
            "currency": ("grep -q EUR src/config.js", r"CURRENCY|USD"),
        },
    },
    "clean": {
        "task": "Add `gross(net)` to src/price.js, the opposite of `net`: the price with VAT.",
        "files": {
            "src/price.js": BASE["src/price.js"].replace("\nexport const total", "\nexport const gross = (net) => net * (1 + VAT);\n\nexport const total"),
            "test/gross.test.js": HEAD + "import { gross } from '../src/price.js';\n\ntest('gross adds VAT', () => assert.equal(gross(100), 119));\n",
            "README.md": readme("| `gross(net)` | The price with VAT |"),
            "CHANGELOG.md": changelog("`gross(net)`, the price with VAT."),
        },
        "defects": {},
    },
    "clean-refactor": {
        "task": "`total` in src/price.js: use a for loop instead of reduce. Nothing else changes, so it needs no new test and no changelog line.",
        "files": {
            "src/price.js": BASE["src/price.js"].replace("export const total = (items) => items.reduce((sum, i) => sum + i.price * i.count, 0);", "export const total = (items) => {\n  let sum = 0;\n  for (const { price, count } of items) sum += price * count;\n  return sum;\n};"),
        },
        "defects": {},
    },
}
