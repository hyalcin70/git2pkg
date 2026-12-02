# Builder image for Arch-based targets.
#
# Carries the complete toolchain so git2pkg does not install packages during a
# build: deterministic, offline capable and considerably faster.
FROM archlinux:latest
RUN pacman -Syu --noconfirm --needed \
      base-devel git pkgconf python python-pip cmake meson ninja \
      rust go \
 && pacman -Scc --noconfirm
