"""Select checks from the full PR diff and verify their Actions results."""

import json
import os
from pathlib import Path
import subprocess
import sys

ROOT_DOCS = {'README.md', 'CONTRIBUTING.md', 'AGENTS.md', 'CLAUDE.md'}
SKILL = 'integrations/agent-skill/'
ORCA = 'integrations/orca/'
# A Rust test compares them with the answers of this build.
RECORDED = ORCA + 'fixtures/'
WORKFLOW = '.github/workflows/ci.yml'


def is_doc(path):
    return path in ROOT_DOCS or (path.startswith(('docs/', SKILL, ORCA)) and path.endswith('.md'))


def select(pr):
    if pr is None:  # workflow_dispatch
        return dict(rust=True, docs=True, skill=True, orca=True)

    # Three dots compare the merge base to the event's head, not the merge commit.
    # With rename detection off, moves appear as a deletion and an addition.
    diff = subprocess.check_output([
        'git', 'diff', '--name-only', '--no-renames', '-z',
        f"{pr['base']['sha']}...{pr['head']['sha']}", '--',
    ])
    paths = os.fsdecode(diff).removesuffix('\0').split('\0')
    skill = any(p.startswith(SKILL) for p in paths)
    code = [p for p in paths if not is_doc(p)]
    return dict(rust=any(p.startswith(RECORDED) or not p.startswith(ORCA) for p in code),
                docs=skill or len(paths) > len(code), skill=skill,
                orca=any(p.startswith(ORCA) or p == WORKFLOW for p in code))


def gate(pr, needs):
    plan = needs['select']['outputs']
    for key in ('rust', 'docs', 'skill', 'orca'):
        if plan.get(key) not in ('true', 'false'):
            raise ValueError(f'Missing or invalid selection: {key}')
    rust = plan['rust'] == 'true'
    docs = plan['docs'] == 'true'
    orca = plan['orca'] == 'true'
    if not (rust or docs or orca) or (plan['skill'] == 'true' and not docs):
        raise ValueError(f'Inconsistent selection: {plan}')
    if pr is None and plan != dict(rust='true', docs='true', skill='true', orca='true'):
        raise ValueError('Manual runs must check everything')

    for job, required in dict(select=True, docs=docs, orca=orca, test=rust, msrv=rust).items():
        result = needs[job]['result']
        expected = 'success' if required else 'skipped'
        if result != expected:
            raise ValueError(f'{job}: expected {expected}, got {result}')
    if rust:
        systems = ['Linux'] if pr and pr['draft'] else ['Linux', 'macOS', 'Windows']
        for system in systems:
            if needs['test']['outputs'].get(system) != 'true':
                raise ValueError(f'Missing test result: {system}')


if __name__ == '__main__':
    event = json.loads(Path(os.environ['GITHUB_EVENT_PATH']).read_bytes())
    pr = None if os.environ['GITHUB_EVENT_NAME'] == 'workflow_dispatch' else event['pull_request']
    if sys.argv[1] == 'select':
        plan = select(pr)
        print(plan)
        with open(os.environ['GITHUB_OUTPUT'], 'a', encoding='utf-8') as output:
            for key, value in plan.items():
                print(f'{key}={str(value).lower()}', file=output)
    elif sys.argv[1] == 'gate':
        gate(pr, json.loads(os.environ['NEEDS']))
    else:
        sys.exit('Expected select or gate')
