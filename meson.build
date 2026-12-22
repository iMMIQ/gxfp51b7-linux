# SPDX-License-Identifier: LGPL-3.0-or-later
project(
  'gxfp51b7',
  'c',
  version: '0.7.0',
  license: 'LGPL-3.0-or-later',
  meson_version: '>= 0.60.0',
  default_options: [
    'c_std=c11',
    'warning_level=2',
    'werror=true',
  ],
)

cc = meson.get_compiler('c')
cargo = find_program('cargo')
sed = find_program('sed')

tod_dep = dependency('libfprint-2-tod-1')
fprint_dep = dependency('libfprint-2')
gio_dep = dependency('gio-2.0')
pam_dep = cc.find_library('pam')
m_dep = cc.find_library('m', required: false)

systemd_dep = dependency('systemd', required: false)
udev_dep = dependency('udev', required: false)

tod_driversdir = get_option('tod_driversdir')
if tod_driversdir == ''
  tod_driversdir = tod_dep.get_variable('tod_driversdir', default_value: get_option('libdir') / 'libfprint-2/tod-1')
endif

systemd_unitdir = get_option('systemd_unitdir')
if systemd_unitdir == ''
  systemd_unitdir = systemd_dep.found() ? systemd_dep.get_variable('systemdsystemunitdir') : '/usr/lib/systemd/system'
endif

udev_rulesdir = get_option('udev_rulesdir')
if udev_rulesdir == ''
  udev_rulesdir = udev_dep.found() ? (udev_dep.get_variable('udevdir') / 'rules.d') : '/usr/lib/udev/rules.d'
endif

installed_bin = get_option('prefix') / get_option('bindir') / 'gxfp51b7'

chicago_root = 'third_party/libfprint-goodix-spi/lib/goodix'
chicago_srcs = files(
  chicago_root / 'chicago/goodix-chicago-bir.c',
  chicago_root / 'chicago/goodix-chicago-calibration.c',
  chicago_root / 'chicago/goodix-chicago-enrollment.c',
  chicago_root / 'chicago/goodix-chicago-feature.c',
  chicago_root / 'chicago/goodix-chicago-late-rejection.c',
  chicago_root / 'chicago/goodix-chicago-late-rejection-compat.c',
  chicago_root / 'chicago/goodix-chicago-match.c',
  chicago_root / 'chicago/goodix-chicago-preprocess.c',
  chicago_root / 'chicago/goodix-chicago-runtime.c',
  chicago_root / 'chicago/goodix-chicago-template.c',
  chicago_root / 'common/goodix-crc.c',
)
chicago_inc = include_directories(
  chicago_root / 'chicago',
  chicago_root / 'common',
)

cargo_build = custom_target(
  'cargo-gxfp51b7',
  output: ['gxfp51b7', 'libgxfp.a'],
  console: true,
  build_always_stale: true,
  command: [
    'sh', '-c',
    'cd "$1" && cargo build --release --locked --target-dir "$2/cargo-target" && cp "$2/cargo-target/release/gxfp51b7" "$3" && cp "$2/cargo-target/release/libgxfp.a" "$4"',
    '--',
    meson.project_source_root(),
    meson.project_build_root(),
    '@OUTPUT0@',
    '@OUTPUT1@',
  ],
  install: true,
  install_dir: [get_option('bindir'), false],
)

chicago_lib = static_library(
  'chicago-runtime',
  chicago_srcs,
  include_directories: chicago_inc,
  dependencies: [gio_dep, m_dep],
  c_args: ['-Wno-error', '-ffunction-sections', '-fdata-sections'],
)

shared_module(
  'libfprint-gxfp51b7',
  files('fprint/gxfp51b7.c'),
  name_prefix: '',
  include_directories: chicago_inc,
  link_with: [chicago_lib],
  objects: [cargo_build[1]],
  dependencies: [tod_dep, fprint_dep, gio_dep, m_dep],
  c_args: ['-ffunction-sections', '-fdata-sections'],
  link_args: ['-Wl,--gc-sections', '-lpthread', '-ldl'],
  install: true,
  install_dir: tod_driversdir,
)

executable(
  'pam_probe',
  files('pam/pam_probe.c'),
  dependencies: [pam_dep],
  install: true,
  install_dir: get_option('libdir') / 'gxfp51b7',
)

vm_service = custom_target(
  'gxfp51b7-vm.service',
  input: 'data/gxfp51b7-vm.service',
  output: 'gxfp51b7-vm.service',
  command: [sed, 's|/usr/local/lib/gxfp51b7/gxfp51b7|' + installed_bin + '|g', '@INPUT@'],
  capture: true,
  install: true,
  install_dir: systemd_unitdir,
)

prewarm_service = custom_target(
  'gxfp51b7-prewarm.service',
  input: 'data/gxfp51b7-prewarm.service',
  output: 'gxfp51b7-prewarm.service',
  command: [sed, 's|/usr/local/lib/gxfp51b7/gxfp51b7|' + installed_bin + '|g', '@INPUT@'],
  capture: true,
  install: true,
  install_dir: systemd_unitdir,
)

sleep_hook = custom_target(
  'gxfp51b7-sleep',
  input: 'data/gxfp51b7-sleep',
  output: 'gxfp51b7',
  command: [sed, 's|/usr/local/lib/gxfp51b7/gxfp51b7|' + installed_bin + '|g', '@INPUT@'],
  capture: true,
  install: true,
  install_mode: 'rwxr-xr-x',
  install_dir: get_option('systemd_sleepdir'),
)

install_data(
  'data/gxfp51b7-vm.socket',
  install_dir: systemd_unitdir,
)

install_data(
  'data/fprintd-gxfp51b7.conf',
  rename: 'gxfp51b7.conf',
  install_dir: systemd_unitdir / 'fprintd.service.d',
)

install_data(
  'data/90-gxfp51b7.rules',
  install_dir: udev_rulesdir,
)

install_data(
  'data/gxfp51b7-sysusers.conf',
  rename: 'gxfp51b7.conf',
  install_dir: get_option('sysusers_dir'),
)
