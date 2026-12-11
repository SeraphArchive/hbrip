# -*- mode: python ; coding: utf-8 -*-
"""Directory-based (onedir) PyInstaller spec for the standalone UnityPy Worker component."""
import os
from PyInstaller.utils.hooks import collect_all, collect_dynamic_libs

WORKER_MODULES = [
    'hbrip_worker',
    'hbrip_worker.config',
    'hbrip_worker.dds',
    'hbrip_worker.extract',
    'hbrip_worker.gltf',
    'hbrip_worker.jsonutil',
    'hbrip_worker.lua',
    'hbrip_worker.luadeobf',
    'hbrip_worker.masterbin',
    'hbrip_worker.naming',
    'hbrip_worker.utf',
    'hbrip_worker.worker',
    'hbrip_worker.worker_entry',
    'hbrip_worker.exporters',
    'hbrip_worker.exporters.font',
    'hbrip_worker.exporters.gameobject',
    'hbrip_worker.exporters.mesh',
    'hbrip_worker.exporters.mono',
    'hbrip_worker.exporters.structdata',
    'hbrip_worker.exporters.subassets',
    'hbrip_worker.exporters.text',
    'hbrip_worker.exporters.texture',
]

datas = []
binaries = []
hiddenimports = list(WORKER_MODULES)
binaries += collect_dynamic_libs('texture2ddecoder')
binaries += collect_dynamic_libs('etcpak')
binaries += collect_dynamic_libs('astc_encoder')
tmp_ret = collect_all('UnityPy', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all(
    'Crypto',
    include_py_files=False,
    filter_submodules=lambda name: not name.startswith('Crypto.SelfTest'),
    exclude_datas=['**/SelfTest/**'],
)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all('archspec', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
datas += [('../schemas/masterbin_schema.json', 'hbrip_worker')]
binaries += collect_dynamic_libs('brotli')
hiddenimports += ['brotli', '_brotli']

a = Analysis(
    ['hbrip_worker/worker_entry.py'],
    pathex=['.'],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=[
        'fmod_toolkit',
        'pyfmodex',
        'Crypto.SelfTest',
        'fsspec.conftest',
        'fsspec.tests',
        'pytest',
        '_pytest',
        'zhconv',
        'rich',
        'psutil',
    ],
    noarchive=False,
    optimize=0,
)
pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name='hbrip-unitypy-worker',
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=os.environ.get('HBRIP_NO_UPX') != '1',
    console=True,
    disable_windowed_traceback=False,
    argv_emulation=False,
)

coll = COLLECT(
    exe,
    a.binaries,
    a.datas,
    strip=False,
    upx=os.environ.get('HBRIP_NO_UPX') != '1',
    upx_exclude=[],
    name='hbrip-unitypy-worker',
)
