<!-- This file is generated. DO NOT EDIT -->

# API

## pamir.v1

<a id="pamir.v1.PlaceholderService"></a>

### PlaceholderService

A stand-in that carries the build from the schema to generated code and
reference until the API's calls are written. It is no part of the API.

<a id="pamir.v1.PlaceholderService.Echo"></a>

#### Echo

Answers with the message it was sent.

- Request: [`EchoRequest`](#pamir.v1.EchoRequest)
- Response: [`EchoResponse`](#pamir.v1.EchoResponse)

<a id="pamir.v1.EchoRequest"></a>

### EchoRequest

What Echo is sent.

| Field | Type | Description |
|---|---|---|
| `text` | `string` | The text to send back. |

<a id="pamir.v1.EchoResponse"></a>

### EchoResponse

What Echo answers.

| Field | Type | Description |
|---|---|---|
| `text` | `string` | The text that was sent. |
