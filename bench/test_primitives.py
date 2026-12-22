import pathlib, sys, unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent / 'field'))
from primitives import invocations


def subs(cmd):
    return [sub for sub, *_ in invocations(cmd)]


class Invocations(unittest.TestCase):
    def test_a_call_inside_a_one_line_loop_or_condition_counts(self):
        self.assertEqual(subs('until ! reeve heavy ls | grep -q x; do sleep 5; done'), ['heavy ls'])
        self.assertEqual(subs('while true; do reeve usage; sleep 9; done'), ['usage'])
        self.assertEqual(subs('if reeve ls | grep x; then reeve close x; else reeve send x hi; fi'),
                         ['ls', 'close', 'send'])
        self.assertEqual(subs('echo until reeve comes'), [])

    def test_only_words_that_look_like_flags_are_kept(self):
        (_, flags, _, _), = invocations('reeve send x "- a private point" "--- also text" --from=me')
        self.assertEqual(flags, ['--from'])


if __name__ == '__main__':
    unittest.main()
