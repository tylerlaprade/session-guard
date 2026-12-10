#!/bin/sh
exec @SESSION_GUARD@ register --tool grok --pid "$PPID"
