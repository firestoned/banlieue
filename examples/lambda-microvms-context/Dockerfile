# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# A minimal Lambda MicroVMs build context for a banlieue VMImage
# BuildContext source. See README.md beside this file.
#
# The service builds this on its managed base (the VMImage's
# microvm.baseImage, al2023-1), starts CMD, waits for the ready hook and
# snapshots memory and disk. Nothing here makes a key or an identity: every
# MicroVM restores the same snapshot, so server.py makes its per-instance
# key in the run hook.
#
# python3 comes from the Amazon Linux repository; the minimal base has no
# interpreter. Builds have the service's default internet egress, so dnf
# reaches the repository.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y python3 && dnf clean all

COPY server.py /app/server.py

# Nothing here needs root: both ports are above 1024 and the server writes
# no files. 65534 is nobody, given by number so the minimal base needs no
# useradd.
USER 65534:65534

# 8080: the application, where the service's HTTPS proxy sends requests.
# 9000: the runtime hooks, the VMImage's microvm.port.
EXPOSE 8080 9000

CMD ["python3", "/app/server.py"]
