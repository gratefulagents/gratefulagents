# Plays the server in the operator's tests on Kind.
FROM docker.io/library/python:3.15-alpine3.25
COPY server.py /server.py
USER 65532
CMD ["python", "-B", "/server.py"]
