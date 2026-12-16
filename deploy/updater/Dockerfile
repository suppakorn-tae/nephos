# Nephos updater: the docker CLI (with `docker compose`) plus python3 for the stdlib-only updater.py.
# It is the only container that mounts the Docker socket (AD-15); the panel never does.
FROM docker:27-cli
RUN apk add --no-cache python3
COPY updater.py /usr/local/bin/updater.py
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
# docker:27-cli sets its own entrypoint (docker-entrypoint.sh); the updater replaces it.
ENTRYPOINT ["python3", "/usr/local/bin/updater.py"]
