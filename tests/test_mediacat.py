from hbrip.mediacat import category_for_bank, category_for_movie


# --- banks: semantic where known, raw-prefix fallback, _misc for no-prefix ---
def test_bank_known_voice():
    assert category_for_bank("VC_AC01_01") == "Voice"
    assert category_for_bank("VP_0001") == "Voice"
    assert category_for_bank("VSB_x") == "Voice"


def test_bank_event_prefix():
    assert category_for_bank("AC03_00") == "Event"


def test_bank_activity_family():
    assert category_for_bank("ActivityAtGym_Morning") == "Event"


def test_bank_system_prefix():
    assert category_for_bank("SYSTEM_01") == "System"
    assert category_for_bank("SI_05") == "System"


def test_bank_unknown_prefix_falls_back_to_prefix():
    assert category_for_bank("SB_12") == "SB"
    assert category_for_bank("Sword_swing") == "Sword"


def test_bank_no_alpha_prefix_is_misc():
    assert category_for_bank("0959476D41C843FF74E7EC94F860B20D") == "_misc"
    assert category_for_bank("12345") == "_misc"


# --- movies: Characters/<code>, variant stripping, keyword/lang folders ---
def test_movie_character():
    assert category_for_movie("1001103_RKayamori") == "Characters/RKayamori"
    assert category_for_movie("1234567_YIzumi") == "Characters/YIzumi"


def test_movie_top_variant_groups_with_character():
    assert category_for_movie("1001107_RKayamori_top") == "Characters/RKayamori"


def test_movie_regularlive_keyword():
    assert category_for_movie("2000001_RegularLive") == "RegularLive"


def test_movie_language_folder():
    assert category_for_movie("1001110_RKayamori_zhTW") == "Localized/zhTW"


def test_movie_no_tag_is_misc():
    assert category_for_movie("1234567") == "_misc"
