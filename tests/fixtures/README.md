# Local test fixtures

Real game inputs are optional and ignored. Supply them under `tests/fixtures`,
or set `HBRIP_TEST_FIXTURES` to a local fixture root with this layout:

- `bsmp/`, `census/`, `batch/`: small sets of Unity bundle files.
- `acb_work/VP_INatsume_Duel.acb` and its paired `.awb`: cue-name checks.
- `awb_<content-hash>` files at the fixture root: extensionless audio banks.
- `masterbin/<table>.bytes`: optional encrypted MasterBin regression samples.

The MasterBin regression tests use MasterOctopusHuntingEnemy, MasterLiveMusic,
MasterCustomDeck, MasterAccessoryLevel, MasterArcadeStageCardGroup and
MasterDailyStamina. Supply these from your own data when running those tests.
Synthetic MasterBin tests exercise the decode chain without game files.

Absent fixtures produce explicit skips. Do not distribute game files, extracted
assets or fixture payloads in repository or source packages. See
[development](../../docs/development.md) for other real-input test variables.
