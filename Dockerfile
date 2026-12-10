# QuQu: one Python file, standard library only, plus git for the pushes.
# Build:  docker build -t ququ .
# Run:    see "Running outside Kubernetes" in the README.
FROM python:3.13-alpine
RUN apk add --no-cache git
COPY ququ.py /app/ququ.py
WORKDIR /work
ENTRYPOINT ["python3", "/app/ququ.py"]