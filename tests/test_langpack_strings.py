from hbrip.langpack.strings import extract


def test_extract_long_and_quoted_in_order():
    src = 'a=[[hello]] b("mid") c=\'q\' d=[[multi\nline]]'
    assert extract(src) == ["hello", "mid", "q", "multi\nline"]


def test_extract_quoted_escapes_decoded():
    assert extract(r'x("a\"b\n")') == ['a"b\n']


def test_extract_ignores_brackets_inside_long():
    # a quote inside a long-bracket is part of the long string, not a new token
    assert extract('[[say "hi"]]') == ['say "hi"']


def test_extract_splits_pipe_choice_lists():
    # Adv.question choice lists [[a|b]] are split on '|' and each choice hashed
    # separately by the game; emit the whole AND each part (alignment-safe).
    assert extract('Adv.question("p",[[入る|入らない]])') == \
        ["p", "入る|入らない", "入る", "入らない"]


def test_extract_no_pipe_unchanged():
    assert extract('[[plain]]') == ["plain"]
    # empty parts are dropped
    assert extract('[[a||b]]') == ["a||b", "a", "b"]

