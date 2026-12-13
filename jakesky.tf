terraform {
  backend "s3" {
    bucket = "jluszcz-tf-state"
    key    = "jakesky"
    region = "us-east-2"
  }
}

# Sourced from environment variables named TF_VAR_${VAR_NAME}
variable "jakesky_skill_id" {}

variable "jakesky_latitude" {}

variable "jakesky_longitude" {}

variable "aws_region" {
  type    = string
  default = "us-east-1"
}

provider "aws" {
  region = var.aws_region
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.2.0"

  name              = "jakesky"
  description       = "Retrieve local weather for commutes and lunchtime"
  github_repository = "jluszcz/JakeSky-rs"
  timeout           = 10
  # Lambda allocates CPU in proportion to memory. At 128 MB a request took
  # ~2s while using 25 MB, against Alexa's 8s limit.
  memory_size = 512

  # Both the IAM grant and the BEDROCK_MODEL_ID the function reads come from
  # this line; rust-utils' DEFAULT_MODEL_ID only matters for local runs.
  # Haiku 4.5 because AWS hasn't granted this account Haiku 5.5 or GPT-6 Luna.
  bedrock_model_id = "us.anthropic.claude-haiku-4-5-20251001-v1:0"

  environment = {
    JAKESKY_LATITUDE  = var.jakesky_latitude
    JAKESKY_LONGITUDE = var.jakesky_longitude
  }

  secrets = ["JAKESKY_API_KEY"]
}

moved {
  from = aws_lambda_function.jakesky
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.jakesky_logs
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.lambda
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}

moved {
  from = aws_iam_policy.bedrock
  to   = module.lambda.aws_iam_policy.bedrock[0]
}

moved {
  from = aws_iam_role_policy_attachment.bedrock
  to   = module.lambda.aws_iam_role_policy_attachment.bedrock[0]
}

resource "aws_lambda_permission" "allow_alexa" {
  statement_id       = "AllowExecutionFromAlexa"
  action             = "lambda:InvokeFunction"
  function_name      = module.lambda.function_name
  principal          = "alexa-appkit.amazon.com"
  event_source_token = var.jakesky_skill_id
}
