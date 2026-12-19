FROM python:3.11-slim

WORKDIR /app

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1

COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt

COPY node_agent.py hub_server.py nodes.example.json ./

# Override CMD to run node_agent.py on each laptop, or keep hub_server.py as default.
EXPOSE 8000 8765
CMD ["python", "hub_server.py"]
