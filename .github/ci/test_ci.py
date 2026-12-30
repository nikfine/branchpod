import unittest
from unittest.mock import patch

from ci import gate, select
from docs import check_links, check_skill


class Selection(unittest.TestCase):
    def plan(self, *paths):
        diff = b''.join(path.encode() + b'\0' for path in paths)
        with patch('subprocess.check_output', return_value=diff) as git:
            plan = select({'base': {'sha': 'base'}, 'head': {'sha': 'head'}})
            git.assert_called_once_with([
                'git', 'diff', '--name-only', '--no-renames', '-z', 'base...head', '--',
            ])
            return plan

    def test_docs(self):
        self.assertEqual(self.plan('README.md', 'AGENTS.md', 'CLAUDE.md', 'docs/a\nb.md'),
                         dict(rust=False, docs=True, skill=False, orca=False))
        self.assertEqual(self.plan('integrations/agent-skill/branchpod/SKILL.md'),
                         dict(rust=False, docs=True, skill=True, orca=False))

    def test_orca_plugin(self):
        self.assertEqual(self.plan('integrations/orca/src/worker.ts', 'integrations/orca/orca-plugin.json'),
                         dict(rust=False, docs=False, skill=False, orca=True))
        # The recorded documents are compared with those of the build, and the job may break with the workflow.
        for path in ('integrations/orca/fixtures/documents.json', '.github/workflows/ci.yml'):
            self.assertEqual(self.plan(path), dict(rust=True, docs=False, skill=False, orca=True))
        self.assertEqual(self.plan('integrations/orca/README.md'),
                         dict(rust=False, docs=True, skill=False, orca=False))
        self.assertEqual(self.plan('integrations/orca/src/worker.ts', 'src/lib.rs', 'README.md'),
                         dict(rust=True, docs=True, skill=False, orca=True))

    def test_conservative_default(self):
        for path in ('Cargo.toml', 'tests/a.rs', '.github/workflows/other.yml', 'docs/a.py',
                     'unknown.md', 'README.md\nsrc/lib.rs', 'integrations/orca-other/a.ts'):
            self.assertEqual(self.plan(path), dict(rust=True, docs=False, skill=False, orca=False))
        self.assertTrue(self.plan()['rust'])

    def test_move_out_of_rust_and_large_mixed_diff(self):
        self.assertEqual(self.plan('src/lib.rs', 'docs/lib.md'),
                         dict(rust=True, docs=True, skill=False, orca=False))
        docs = [f'docs/{i}.md' for i in range(3100)]
        self.assertEqual(self.plan(*docs, 'src/lib.rs', 'integrations/agent-skill/README.md',
                                   'integrations/orca/src/worker.ts'),
                         select(None))
        self.assertEqual(select(None), dict(rust=True, docs=True, skill=True, orca=True))


class Gate(unittest.TestCase):
    def setUp(self):
        self.plan = dict(rust='true', docs='true', skill='true', orca='true')
        self.systems = dict(Linux='true', macOS='true', Windows='true')
        self.needs = dict(select=dict(result='success', outputs=self.plan),
                          docs=dict(result='success'), msrv=dict(result='success'),
                          orca=dict(result='success'),
                          test=dict(result='success', outputs=self.systems))

    def test_draft_to_ready(self):
        gate(None, self.needs)
        gate({'draft': False}, self.needs)
        del self.systems['Windows'], self.systems['macOS']
        gate({'draft': True}, self.needs)
        self.assertRaises(ValueError, gate, {'draft': False}, self.needs)
        self.assertRaises(ValueError, gate, None, self.needs)

    def test_only_selected_skips(self):
        self.plan['rust'] = 'false'
        self.needs['test']['result'] = self.needs['msrv']['result'] = 'skipped'
        gate({'draft': False}, self.needs)
        self.assertRaises(ValueError, gate, None, self.needs)
        self.plan['docs'] = self.plan['skill'] = 'false'
        self.needs['docs']['result'] = 'skipped'
        gate({'draft': False}, self.needs)
        self.plan['orca'] = 'false'
        self.needs['orca']['result'] = 'skipped'
        self.assertRaises(ValueError, gate, {'draft': False}, self.needs)
        self.plan.clear()
        self.assertRaises(ValueError, gate, {'draft': True}, self.needs)

    def test_every_selected_job_must_succeed(self):
        for job in self.needs.values():
            for result in ('skipped', 'failure', 'cancelled', ''):
                job['result'] = result
                self.assertRaises(ValueError, gate, {'draft': False}, self.needs)
            job['result'] = 'success'


class Docs(unittest.TestCase):
    def test_local_links(self):
        pages = {'docs/a.md': '[a](../README.md#an-example) [b](https://example.org)',
                 'README.md': '## An `example`'}
        check_links(set(pages), pages)
        pages['README.md'] = '## Renamed'
        self.assertRaises(ValueError, check_links, set(pages), pages)
        del pages['README.md']
        self.assertRaises(ValueError, check_links, set(pages), pages)

    def test_examples_are_not_links_or_headings(self):
        for fence in ('```', '~~~'):
            example = f'{fence}sh\n# bash\n[example](placeholder.md)\n{fence}\n'
            pages = {'README.md': example + '## Real\n[ok](#real)'}
            check_links(set(pages), pages)
            pages['README.md'] += '\n[bad](#bash)'
            self.assertRaises(ValueError, check_links, set(pages), pages)

    def test_directory_links(self):
        pages = {'README.md': '[design](docs/design/)'}
        check_links({'README.md', 'docs/design/notes.md'}, pages)
        self.assertRaises(ValueError, check_links, {'README.md', 'docs/design.md'}, pages)

    def test_skill(self):
        text = '---\nname: branchpod\ndescription: Help\n---\nInstructions'
        check_skill(text)
        self.assertRaises(ValueError, check_skill, text.replace('Help\n---', 'Help---'))
        for field in ('branchpod', 'Help', 'Instructions'):
            self.assertRaises(ValueError, check_skill, text.replace(field, ''))


if __name__ == '__main__':
    unittest.main()
